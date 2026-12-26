//! The values the device tools answer with: devices, and what each Mac reports.

use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Device {
    pub(crate) host_id: String,
    pub(crate) id: String,
    pub(crate) platform: String,
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) booted: bool,
    pub(crate) physical: bool,
}

/// A thread's open device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Session {
    pub(crate) thread_id: String,
    pub(crate) host_id: String,
    pub(crate) device_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct HostStatus {
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

impl HostStatus {
    pub(crate) fn new(status: &str, detail: Option<String>) -> Self {
        Self {
            status: status.to_owned(),
            detail,
        }
    }
}

/// Whether a Mac can run devices of a platform now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Availability {
    pub(crate) platform: String,
    pub(crate) available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}
