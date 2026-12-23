//! HTTP-only grants for a Mac's device relay and its reported platform state.
use crate::remote_control_token::{self as token, UNSUPPORTED_PLATFORM};
use orbit_gateway_operations::{
    Body, DecodeError, ErrorCode, FORBIDDEN, Location, Method, NOT_FOUND_RESPONSE, Operation,
    Parameter, Reply, Response, Schema, VALIDATION_FAILED_RESPONSE, wire,
};
use serde::{Deserialize, Serialize};

/// One platform's effective readiness on a physical Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum DeviceStatus {
    /// The service is starting.
    Starting,
    /// Devices are available.
    Ready,
    /// Xcode is unavailable.
    XcodeMissing,
    /// The Android SDK is unavailable.
    AndroidSdkMissing,
    /// The Mac or platform is offline.
    Offline,
}

/// Independent platform observations. Absent platforms have no report yet.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DevicePlatforms {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// iOS Simulator status.
    pub ios: Option<DeviceStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Android emulator status.
    pub android: Option<DeviceStatus>,
}

/// A device grant never authorizes Screen access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum DeviceScope {
    /// Read device inventory and screenshots.
    DevicesRead,
    /// Open and operate device sessions.
    DevicesOperate,
    /// Use devices as a vouched Instance.
    DevicesAgent,
}

/// Agent scope requires a vouched Instance and cannot be requested by a viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DeviceTokenRequest {
    /// Requested device access.
    pub scope: DeviceScope,
}

/// The target cannot currently serve devices.
pub const UNAVAILABLE: ErrorCode = ErrorCode {
    status: 409,
    code: "devices.unavailable",
};

/// The HTTP device grant operation.
pub const OPERATION: Operation = Operation {
    name: "devices:token",
    operation_id: "devices-token",
    method: Method::Post,
    path: "/api/v1/nodes/{node}/devices/token",
    summary: "Issue a device relay token for a Mac",
    description: "Requires a known WireGuard viewer with access to the target node and an online Mac with Simulators enabled. Request devices_read or devices_operate. The Hub refuses devices_agent without a vouched Instance. The signed v2 token binds the target, viewer node and WireGuard IP, scope, issue time, 60 second expiry and single-use jti. Connect to port 3782 on the Mac's WireGuard address.",
    tags: &["Nodes"],
    auth: token::OPERATION.auth,
    parameters: &[Parameter::Component {
        name: "node",
        location: Location::Path,
        component: "NodeName",
    }],
    request_schema: Some("DeviceTokenRequest"),
    responses: &[
        token::SUCCESS,
        FORBIDDEN,
        NOT_FOUND_RESPONSE,
        Response {
            status: 409,
            body: Body::Json {
                description: "The target is not a Mac (`node.unsupported_platform`), is offline, lacks a WireGuard address or has Simulators off (`devices.unavailable`).",
                schema: Schema::Component("ErrorResponse"),
                examples: &[],
            },
            codes: &[UNSUPPORTED_PLATFORM, UNAVAILABLE],
            headers: &[],
        },
        VALIDATION_FAILED_RESPONSE,
    ],
};

/// Decode the same no-store connection envelope as Screen.
pub fn decode(status: u16, body: &[u8]) -> Result<Reply<token::Answer>, DecodeError> {
    wire::decode(&OPERATION, status, body, wire::data_of)
}
