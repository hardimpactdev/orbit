//! Installs extension-managed files in a seed clone, under the agent user's home.

use orbit_proto::{ActionError, instance::AgentHomeFile};

use super::{AGENT_UID, incus};

const HOME: &str = "/home/agent";

pub(super) fn validate(files: &[AgentHomeFile]) -> Result<(), ActionError> {
    if files
        .iter()
        .all(|file| AgentHomeFile::valid_path(&file.path))
    {
        Ok(())
    } else {
        Err("agent bootstrap paths must be relative to ~/.orbit".into())
    }
}

pub(super) fn install(project: &str, name: &str, files: &[AgentHomeFile]) -> Result<(), String> {
    for file in files {
        let path = format!("{HOME}/{}", file.path);
        incus::push_file_changed(
            project,
            name,
            &path,
            AGENT_UID,
            AGENT_UID,
            file.mode(),
            file.content.as_bytes(),
        )?;
    }
    Ok(())
}
