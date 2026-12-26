//! The device service: what the `/mcp` device tools, the device command and the end of a thread
//! or an agent session share.

use std::{io, path::Path, sync::Arc};

use conn_hub_api::contract::device_relay::Action;

use crate::{
    errors::DeviceError,
    macs::{CommandOwner, MacAccess, Macs},
};

/// The devices of the Macs that Orbit lets this Instance's agents use. A server that reaches no
/// Mac has none of these. Cheap to clone.
#[derive(Clone)]
pub struct Devices(pub(crate) Arc<Macs>);

impl std::fmt::Debug for Devices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Devices").finish_non_exhaustive()
    }
}

impl Devices {
    pub fn new(access: MacAccess) -> Self {
        Self(Arc::new(Macs::new(access)))
    }

    /// Closes the thread's sessions. An error means some are still open, so the caller tries
    /// again.
    pub async fn cleanup_thread(&self, thread_id: &str) -> Result<(), DeviceError> {
        self.0.cleanup_thread(thread_id).await
    }

    /// Ends the commands of an agent session that is over. Its credential may live on for the
    /// thread's next session, and the device sessions stay the thread's.
    pub fn end_commands(&self, provider_session_id: &str) {
        self.0.end_commands(provider_session_id);
    }

    /// Whom the command `id` answers to; `None` once it ended.
    pub fn command_owner(&self, id: &str) -> Option<CommandOwner> {
        self.0.command_owner(id)
    }

    /// Runs one action of the command `id` on its device. The caller has checked its owner.
    pub async fn run_command(&self, id: &str, action: Action) -> Result<(), DeviceError> {
        self.0.act(id, action).await
    }

    /// Closes every session as the server stops. The caller bounds it.
    pub async fn close_all(&self) {
        self.0.close_all().await;
    }
}

/// Removes what earlier versions wrote into the server's own state folder to reach devices
/// without asking the Hub: agents' commands (`device/targets`) and the addresses and tokens of
/// device daemons (`device/hosts`). Nothing else is touched. Blocking.
pub fn remove_retired_access(state_dir: &Path) {
    for name in ["targets", "hosts"] {
        let folder = state_dir.join("device").join(name);
        if let Err(error) = std::fs::remove_dir_all(&folder)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!(
                "conn-server: failed to remove {}: {error}",
                folder.display()
            );
        }
    }
}
