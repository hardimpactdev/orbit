//! Installs extension-managed files in a seed clone, under the agent user's home.

use std::time::{Duration, Instant};

use orbit_incus::{FileKind, FileOwner, FilePath, Local};
use orbit_proto::{ActionError, instance::AgentHomeFile};

use super::{AGENT_UID, incus};

const HOME: &str = "/home/agent";

/// `~/.orbit` and the folders in it: the agent user's own and closed, as on a macOS task instance.
const AGENT_DIR: FileOwner = FileOwner {
    uid: AGENT_UID,
    gid: AGENT_UID,
    mode: 0o700,
};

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
    install_with(&Local::default(), project, name, files)
}

fn install_with(
    client: &Local,
    project: &str,
    name: &str,
    files: &[AgentHomeFile],
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(300);
    for file in files {
        // The file push makes a missing parent folder root's; make the ones under `~` the agent user's first.
        for (end, _) in file.path.match_indices('/') {
            let folder = format!("{HOME}/{}", &file.path[..end]);
            agent_folder(client, project, name, &folder, deadline)?;
        }
        let path = format!("{HOME}/{}", file.path);
        incus::push_file_changed_with(
            client,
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

/// Makes `folder` as the agent user's closed folder when it is missing. An existing folder stays as it is.
fn agent_folder(
    client: &Local,
    project: &str,
    name: &str,
    folder: &str,
    deadline: Instant,
) -> Result<(), String> {
    let path = FilePath::new(project, name, folder).map_err(incus::incus_error)?;
    match client
        .stat_file(path, deadline)
        .map_err(incus::incus_error)?
    {
        Some(info) if info.kind == FileKind::Directory => Ok(()),
        Some(_) => Err(format!("file.ensure_failed: {folder} is not a directory")),
        None => {
            client
                .make_dir(path, AGENT_DIR, deadline)
                .map_err(incus::incus_error)?;
            let info = client
                .stat_file(path, deadline)
                .map_err(incus::incus_error)?;
            if info.is_some_and(|info| info.kind == FileKind::Directory && info.owner == AGENT_DIR)
            {
                Ok(())
            } else {
                Err(format!("file.ensure_failed: {folder} read-back"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILES: &str = "/1.0/instances/task-1/files?project=p&path=";

    fn url(path: &str) -> String {
        format!("{FILES}{}", path.replace('/', "%2F"))
    }

    /// `~/.orbit` and `~/.orbit/receipt` are the agent user's (`0700`), not root's; the files are too.
    #[test]
    fn the_orbit_folders_and_files_belong_to_the_agent_user() {
        let fake = orbit_incus::fake::Fake::new();
        let local = Local::at(&fake.socket());
        // A stopped guest takes each file directly; a running one stages it first, as `incus` tests cover.
        fake.insert(
            "/1.0/instances/task-1?project=p",
            serde_json::json!({"status": "Stopped"}),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let root = FileOwner {
            uid: 0,
            gid: 0,
            mode: 0o755,
        };
        for folder in ["/home", HOME] {
            local
                .make_dir(
                    FilePath::new("p", "task-1", folder).unwrap(),
                    root,
                    deadline,
                )
                .unwrap();
        }
        let files = [
            AgentHomeFile {
                path: ".orbit/receipt/SKILL.md".into(),
                content: "skill".into(),
                executable: false,
            },
            AgentHomeFile {
                path: ".orbit/orbit-receipt".into(),
                content: "#!/usr/bin/env python3\n".into(),
                executable: true,
            },
        ];
        install_with(&local, "p", "task-1", &files).unwrap();
        // Run again, as a retried create does: nothing changes.
        install_with(&local, "p", "task-1", &files).unwrap();

        let agent = |mode| (AGENT_UID, AGENT_UID, mode);
        for folder in [".orbit", ".orbit/receipt"] {
            assert_eq!(
                fake.guest_file(&url(&format!("{HOME}/{folder}")))
                    .unwrap()
                    .0,
                agent(0o700),
                "{folder}"
            );
        }
        assert_eq!(
            fake.guest_file(&url(&format!("{HOME}/.orbit/receipt/SKILL.md"))),
            Some((agent(0o600), b"skill".to_vec()))
        );
        assert_eq!(
            fake.guest_file(&url(&format!("{HOME}/.orbit/orbit-receipt")))
                .unwrap()
                .0,
            agent(0o700)
        );
    }
}
