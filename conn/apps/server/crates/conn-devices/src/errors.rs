//! Why a device tool failed: the tag its structured answer carries and the text the agent reads.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceError {
    /// The tool could not run; the text says why and what to do.
    Tool(String),
    /// The Mac answered `device_screenshot` without a whole PNG.
    NoPicture,
}

impl DeviceError {
    pub fn tool(reason: impl Into<String>) -> Self {
        Self::Tool(reason.into())
    }

    pub fn tag(&self) -> &'static str {
        match self {
            Self::Tool(_) => "DeviceToolUnavailableError",
            Self::NoPicture => "DeviceOperationError",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Tool(reason) => reason.clone(),
            Self::NoPicture => {
                "Device screenshot failed: The device hub could not complete the request.".into()
            }
        }
    }
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for DeviceError {}
