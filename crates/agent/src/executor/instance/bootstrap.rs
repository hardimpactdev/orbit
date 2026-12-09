//! Installs extension-managed files in a seed clone, under the agent user's home.

use orbit_proto::{ActionError, instance::AgentHomeFile};

use super::{AGENT_UID, incus};

const HOME: &str = "/home/agent";

pub(super) fn validate(files: &[AgentHomeFile]) -> Result<(), ActionError> {
    for file in files {
        let path = &file.path;
        if !path.starts_with(".orbit/")
            || path.len() > 200
            || path.split('/').any(|part| {
                matches!(part, "" | "." | "..")
                    || !part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            })
        {
            return Err("agent bootstrap paths must be relative to ~/.orbit".into());
        }
    }
    Ok(())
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
            if file.executable { "0700" } else { "0600" },
            file.content.as_bytes(),
        )?;
    }
    Ok(())
}
