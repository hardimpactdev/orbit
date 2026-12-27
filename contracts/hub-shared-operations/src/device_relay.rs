//! The device relay a Mac serves on its WireGuard address, for simulators and emulators.
//!
//! The Hub issues one short-lived token per connection (`devices:node-token`), sent as its bearer. The Mac serves two
//! kinds of connection at `http://<node wireguard_ip>:3790`:
//!
//! - A WebSocket at [`PATH`]. Each text frame from the client is one [`Request`] and gets one [`Reply`], in order. A
//!   connection's [`DeviceScope`] decides which requests it may send ([`Request::allowed_for`]).
//! - One request or stream below [`VENDOR_PATH`], for people only: the engine's own video, events and input of one named
//!   device. Input WebSockets and stream tuning need [`DeviceScope::Operate`].
//!
//! The relay forwards nothing else to the tools behind it.

use serde::{Deserialize, Serialize};

/// The relay's TCP port on the Mac's WireGuard address. Outside the Remote Control port (3780) and the default Conn
/// range (3800-3999); the Hub never reserves it for an Instance, whatever range it is configured with.
pub const PORT: u16 = 3790;

/// The path of the typed connection.
pub const PATH: &str = "/v1/devices";

/// Where the engine's streams start: `serve-sim` for iOS and `serve-emu` for Android. An `agent` token never opens one.
pub const VENDOR_PATH: &str = "/api/device-hub/vendor";

/// What a device token lets its holder do. Remote Control's `control` is no device scope and no device scope is
/// Remote Control's, so neither token works for the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceScope {
    /// List devices and watch one that already runs.
    Read,
    /// [`Self::Read`], and start and control devices.
    Operate,
    /// [`Self::Operate`] for an agent in a vouched Instance, except [`Request::Shutdown`]. The Mac ends these connections alone when its
    /// `devices_allow_agents` setting goes off.
    Agent,
}

impl DeviceScope {
    /// The scope as the wire writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Operate => "operate",
            Self::Agent => "agent",
        }
    }

    /// Reads the wire form. Any other text is no scope.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [Self::Read, Self::Operate, Self::Agent]
            .into_iter()
            .find(|scope| scope.as_str() == text)
    }
}

/// A device platform a Mac serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevicePlatform {
    /// An iOS Simulator device.
    Ios,
    /// An Android emulator.
    Android,
}

/// One request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// List the Mac's devices. Answers [`Reply::Inventory`].
    Inventory {},
    /// Open a session on a device. Answers [`Reply::Session`]. `start` boots a stopped device and needs
    /// [`DeviceScope::Operate`]; without it a stopped device is [`RelayError::DeviceStopped`].
    Session {
        /// The [`Device::id`].
        device_id: String,
        /// Boot the device when it is stopped.
        #[serde(default)]
        start: bool,
    },
    /// Send one input to a session's device. Answers [`Reply::Done`].
    Action {
        /// The session to act on.
        session_id: String,
        /// The input.
        action: Action,
    },
    /// Read the session's screen. Answers [`Reply::Screenshot`].
    Screenshot {
        /// The session to read.
        session_id: String,
    },
    /// End a session. The device keeps running. Answers [`Reply::Done`].
    Close {
        /// The session to end.
        session_id: String,
    },
    /// Power a running device off, for everyone who uses it. Answers [`Reply::Done`] once it stopped. People only.
    Shutdown {
        /// The [`Device::id`].
        device_id: String,
        /// The [`Device::name`] the caller means. An Android serial is only a port, which another virtual device can
        /// have by now: that one is [`RelayError::DeviceNotFound`].
        name: String,
    },
}

impl Request {
    /// Whether a connection with `scope` may send this request.
    #[must_use]
    pub const fn allowed_for(&self, scope: DeviceScope) -> bool {
        match scope {
            DeviceScope::Operate => true,
            DeviceScope::Agent => !matches!(self, Self::Shutdown { .. }),
            DeviceScope::Read => !matches!(
                self,
                Self::Action { .. } | Self::Session { start: true, .. } | Self::Shutdown { .. }
            ),
        }
    }
}

/// One input. Coordinates are pixels of the session's screen, from its top left corner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Touch one point.
    Tap {
        /// Horizontal pixel.
        x: u32,
        /// Vertical pixel.
        y: u32,
    },
    /// Drag from one point to another.
    Swipe {
        /// Where the touch starts: horizontal pixel.
        from_x: u32,
        /// Where the touch starts: vertical pixel.
        from_y: u32,
        /// Where the touch ends: horizontal pixel.
        to_x: u32,
        /// Where the touch ends: vertical pixel.
        to_y: u32,
        /// How long the drag takes.
        duration_ms: u32,
    },
    /// Type text into the focused field.
    Text {
        /// The text.
        text: String,
    },
    /// Press a hardware button.
    Button {
        /// The button.
        button: Button,
    },
    /// Bring an installed app to the front, starting it when needed.
    Launch {
        /// The bundle ID or package name.
        app_id: String,
    },
}

/// A hardware button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    /// Go to the home screen.
    Home,
    /// Android's Back.
    Back,
    /// Lock or wake the screen.
    Lock,
}

/// One reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    /// The Mac's devices.
    Inventory {
        /// Every device, on every ready platform.
        devices: Vec<Device>,
    },
    /// An open session.
    Session {
        /// Names the session on this connection. It ends with the connection.
        session_id: String,
        /// Screen width in pixels.
        width: u32,
        /// Screen height in pixels.
        height: u32,
    },
    /// The session's screen.
    Screenshot {
        /// A PNG, standard base64.
        png: String,
    },
    /// The request ran and answers nothing else.
    Done {},
    /// The request did not run.
    Error {
        /// Why.
        error: RelayError,
    },
}

/// One device in the inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    /// Names the device on this Mac.
    pub id: String,
    /// The name people see.
    pub name: String,
    /// Its platform.
    pub platform: DevicePlatform,
    /// Whether it runs now.
    pub running: bool,
}

/// Why a request did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayError {
    /// The frame is no [`Request`].
    Invalid,
    /// The connection's scope does not allow the request.
    ScopeRequired,
    /// The device's platform is not ready.
    PlatformUnavailable,
    /// No device has this ID.
    DeviceNotFound,
    /// The device is stopped and the request does not start it.
    DeviceStopped,
    /// No open session on this connection has this ID.
    SessionNotFound,
    /// The device refused or failed.
    Failed,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "test fixtures")]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(value: serde_json::Value) -> Request {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn devices_read_never_starts_or_controls_a_device() {
        let watch = request(json!({"op": "session", "device_id": "a"}));
        let start = request(json!({"op": "session", "device_id": "a", "start": true}));
        let tap = request(
            json!({"op": "action", "session_id": "s", "action": {"type": "tap", "x": 1, "y": 2}}),
        );
        for allowed in [
            request(json!({"op": "inventory"})),
            watch,
            request(json!({"op": "screenshot", "session_id": "s"})),
            request(json!({"op": "close", "session_id": "s"})),
        ] {
            assert!(allowed.allowed_for(DeviceScope::Read), "{allowed:?}");
        }
        for refused in [start, tap] {
            assert!(!refused.allowed_for(DeviceScope::Read), "{refused:?}");
            assert!(refused.allowed_for(DeviceScope::Operate));
            assert!(refused.allowed_for(DeviceScope::Agent));
        }
    }

    #[test]
    fn devices_only_people_who_operate_power_a_device_off() {
        let off = request(json!({"op": "shutdown", "device_id": "a", "name": "A"}));
        assert!(off.allowed_for(DeviceScope::Operate));
        assert!(!off.allowed_for(DeviceScope::Read));
        assert!(!off.allowed_for(DeviceScope::Agent));
        let unnamed = json!({"op": "shutdown", "device_id": "a"});
        assert!(serde_json::from_value::<Request>(unnamed).is_err());
    }

    #[test]
    fn devices_requests_carry_no_generic_forwarding() {
        for unknown in [
            json!({"op": "proxy", "path": "/"}),
            json!({"op": "inventory", "url": "http://127.0.0.1"}),
            json!({"op": "action", "session_id": "s", "action": {"type": "shell", "cmd": "id"}}),
        ] {
            assert!(serde_json::from_value::<Request>(unknown).is_err());
        }
    }

    #[test]
    fn devices_scopes_read_only_their_own_names() {
        for scope in [DeviceScope::Read, DeviceScope::Operate, DeviceScope::Agent] {
            assert_eq!(DeviceScope::parse(scope.as_str()), Some(scope));
            assert_eq!(json!(scope), json!(scope.as_str()));
        }
        assert_eq!(DeviceScope::parse("control"), None);
    }
}
