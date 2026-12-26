//! `device_list`, `device_open`, `device_screenshot` and `device_close`: simulators and emulators
//! on the Macs Orbit lets this Instance's agents use, and the command `device_open` returns. The
//! logic is `conn_devices::tool_api`; this file checks the caller and renders the answers. Which
//! Macs a caller may use is the Hub's to say, on each operation.

use std::sync::Arc;

use super::{Args, Cx, ToolError, ToolResult};
use crate::{Caller, McpService};
use conn_devices::{Action, CommandOwner, DeviceError, command, tool_api};
use serde_json::Value;

fn message(error: DeviceError) -> ToolError {
    ToolError::Message(error.message())
}

pub(super) async fn call(cx: &Cx<'_>, name: &str, args: &Args) -> ToolResult {
    let caller = cx.require_thread("This tool")?.clone();
    if matches!(name, "device_open" | "device_close") {
        cx.writing_caller().await?;
    }
    let Some(devices) = cx.service.devices_for(&caller).cloned() else {
        return Err(denied(name));
    };
    let args = Value::Object(args.clone());
    match name {
        "device_list" => tool_api::device_list(&devices, &caller.thread_id, &args)
            .await
            .map_err(message),
        "device_open" => {
            let owner = CommandOwner {
                thread_id: caller.thread_id,
                provider_session_id: caller.provider_session_id,
            };
            tool_api::device_open(&devices, owner, cx.service.origin(), &args)
                .await
                .map_err(message)
        }
        "device_close" => tool_api::device_close(&devices, &caller.thread_id, &args)
            .await
            .map_err(message),
        _ => match tool_api::device_screenshot(&devices, &caller.thread_id, &args).await {
            Ok((mut metadata, data)) => {
                metadata["screenshot"]["data"] = Value::String(data);
                Ok(metadata)
            }
            Err(error) => Err(ToolError::Image {
                tag: error.tag(),
                operation: "screenshot",
                message: tool_api::screenshot_failure_text(&error),
            }),
        },
    }
}

fn denied(name: &str) -> ToolError {
    let error = DeviceError::tool(tool_api::ACCESS_OFF);
    if name == "device_screenshot" {
        return ToolError::Image {
            tag: error.tag(),
            operation: "screenshot",
            message: error.message(),
        };
    }
    message(error)
}

/// Why a device command did not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceCommandError {
    /// The caller proved no live agent session.
    Unauthenticated,
    /// The command's device session, or the agent session that opened it, is over.
    Ended,
    /// Another thread's agent called it.
    OtherThread,
    /// The caller may not act now.
    Refused(String),
    /// The Mac, or Orbit for it, did not run the action.
    Failed(String),
}

impl DeviceCommandError {
    pub fn message(&self) -> &str {
        match self {
            Self::Unauthenticated => command::UNAUTHENTICATED,
            Self::Ended => command::ENDED,
            Self::OtherThread => {
                "This device command belongs to another thread. Call device_open in this thread."
            }
            Self::Refused(message) | Self::Failed(message) => message,
        }
    }
}

/// Runs one action of the command `id`. The credential says who calls; the command's owner is only
/// compared with that. Then the caller passes the checks `device_open` makes.
pub(crate) async fn run_command(
    service: &Arc<McpService>,
    credential: &str,
    id: &str,
    action: Action,
) -> Result<(), DeviceCommandError> {
    let caller = service
        .resolve_device_credential(credential)
        .ok_or(DeviceCommandError::Unauthenticated)?;
    let Some(devices) = service.devices_for(&caller) else {
        return Err(DeviceCommandError::Refused(tool_api::ACCESS_OFF.into()));
    };
    let owner = devices.command_owner(id).ok_or(DeviceCommandError::Ended)?;
    if owner.thread_id != caller.thread_id {
        return Err(DeviceCommandError::OtherThread);
    }
    if owner.provider_session_id != caller.provider_session_id {
        return Err(DeviceCommandError::Ended);
    }
    let caller = Caller::Thread(caller);
    let cx = Cx {
        service,
        caller: &caller,
        origin: None,
    };
    if let Err(error) = cx.writing_caller().await {
        return Err(DeviceCommandError::Refused(match error {
            ToolError::Failure { message, .. } | ToolError::Message(message) => message,
            _ => "The calling thread may not act now.".into(),
        }));
    }
    devices
        .run_command(id, action)
        .await
        .map_err(|error| DeviceCommandError::Failed(error.message()))
}
