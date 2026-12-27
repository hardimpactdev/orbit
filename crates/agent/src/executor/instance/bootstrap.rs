//! Installs extension-managed files under the agent user's home: in a seed clone, and in a task Instance before a turn.

use std::time::{Duration, Instant};

use orbit_incus::{FileKind, FileOwner, FilePath, Local, LocalCommand};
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

pub(super) fn install(
    project: &str,
    name: &str,
    files: &[AgentHomeFile],
    deadline: Instant,
) -> Result<(), String> {
    let client = Local::default();
    let run = |uid: u32, argv: &[&str]| guest_command(&client, project, name, uid, argv, deadline);
    install_with(&client, project, name, files, &run, deadline)
}

/// Makes `files` current in an existing task Instance before a turn. Any other Instance is left alone.
pub(crate) fn sync(
    project: &str,
    name: &str,
    files: &[AgentHomeFile],
    deadline: Instant,
) -> Result<(), String> {
    validate(files).map_err(|error| error.to_string())?;
    let restricted =
        incus::read(project, name)?.is_some_and(|read| super::github::restricted(&read));
    if !restricted {
        return Err("no restricted Instance on this node".into());
    }
    install(project, name, files, deadline)
}

/// Runs `argv` in the guest as `uid` (its group too). A command that exits other than 0 fails with its program's name.
fn guest_command(
    client: &Local,
    project: &str,
    name: &str,
    uid: u32,
    argv: &[&str],
    deadline: Instant,
) -> Result<(), String> {
    let label = argv.first().copied().unwrap_or("exec");
    let argv: Vec<String> = argv.iter().map(|arg| (*arg).to_owned()).collect();
    let done = client
        .exec(
            project,
            name,
            &LocalCommand {
                argv: &argv,
                uid,
                gid: uid,
                cwd: "/",
                stdin: None,
                max_output: 16 * 1024,
            },
            deadline.min(Instant::now() + Duration::from_secs(30)),
        )
        .map_err(|error| format!("{label}: {}", error.code))?;
    if done.code == 0 {
        Ok(())
    } else {
        Err(format!("{label} exited with {}", done.code))
    }
}

/// Runs a guest command as a user: `(uid, argv)`.
type Run<'a> = dyn Fn(u32, &[&str]) -> Result<(), String> + 'a;

fn install_with(
    client: &Local,
    project: &str,
    name: &str,
    files: &[AgentHomeFile],
    run: &Run<'_>,
    deadline: Instant,
) -> Result<(), String> {
    for file in files {
        // The file push makes a missing parent folder root's; make the ones under `~` the agent user's first.
        for (end, _) in file.path.match_indices('/') {
            let folder = format!("{HOME}/{}", &file.path[..end]);
            agent_folder(client, project, name, &folder, run, deadline)?;
        }
        let path = format!("{HOME}/{}", file.path);
        let owner = incus::file_owner(AGENT_UID, AGENT_UID, file.mode())?;
        incus::ensure_guest_file(
            client,
            project,
            name,
            &path,
            owner,
            file.content.as_bytes(),
            deadline,
        )?;
    }
    Ok(())
}

/// Makes `folder` the agent user's closed folder: made when missing, its owner and mode set when another user's or
/// open. A link there is refused, never followed.
fn agent_folder(
    client: &Local,
    project: &str,
    name: &str,
    folder: &str,
    run: &Run<'_>,
    deadline: Instant,
) -> Result<(), String> {
    let path = FilePath::new(project, name, folder).map_err(incus::incus_error)?;
    match client
        .stat_file(path, deadline)
        .map_err(incus::incus_error)?
    {
        Some(info) if info.kind == FileKind::Directory && info.owner == AGENT_DIR => return Ok(()),
        Some(info) if info.kind == FileKind::Directory => {
            // `chown -h` changes a link that replaced the folder since, never its target. The mode is set as the agent
            // user, who can then only reach what it owns.
            let owner = format!("{AGENT_UID}:{AGENT_UID}");
            run(0, &["/bin/chown", "-h", "--", &owner, folder])?;
            run(AGENT_UID, &["/bin/chmod", "0700", "--", folder])?;
        }
        Some(info) if info.kind == FileKind::Symlink => {
            return Err(format!("file.ensure_failed: {folder} is a link"));
        }
        Some(_) => return Err(format!("file.ensure_failed: {folder} is not a directory")),
        None => client
            .make_dir(path, AGENT_DIR, deadline)
            .map_err(incus::incus_error)?,
    }
    let info = client
        .stat_file(path, deadline)
        .map_err(incus::incus_error)?;
    if info.is_some_and(|info| info.kind == FileKind::Directory && info.owner == AGENT_DIR) {
        Ok(())
    } else {
        Err(format!("file.ensure_failed: {folder} read-back"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    const FILES: &str = "/1.0/instances/task-1/files?project=p&path=";
    const ROOT: FileOwner = FileOwner {
        uid: 0,
        gid: 0,
        mode: 0o755,
    };

    fn url(path: &str) -> String {
        format!("{FILES}{}", path.replace('/', "%2F"))
    }

    fn at(path: &str) -> FilePath<'_> {
        FilePath::new("p", "task-1", path).unwrap()
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    /// A stopped guest with `/home/agent`: it takes each file directly; a running one stages it first, as the `incus`
    /// tests cover.
    fn guest() -> (orbit_incus::fake::Fake, Local) {
        let fake = orbit_incus::fake::Fake::new();
        let local = Local::at(&fake.socket());
        fake.insert(
            "/1.0/instances/task-1?project=p",
            serde_json::json!({"status": "Stopped"}),
        );
        for folder in ["/home", HOME] {
            local.make_dir(at(folder), ROOT, deadline()).unwrap();
        }
        (fake, local)
    }

    fn files() -> [AgentHomeFile; 2] {
        [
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
        ]
    }

    fn no_command(uid: u32, argv: &[&str]) -> Result<(), String> {
        panic!("unexpected guest command as {uid}: {argv:?}")
    }

    fn agent(mode: u32) -> (u32, u32, u32) {
        (AGENT_UID, AGENT_UID, mode)
    }

    fn owner(fake: &orbit_incus::fake::Fake, path: &str) -> (u32, u32, u32) {
        fake.guest_file(&url(&format!("{HOME}/{path}"))).unwrap().0
    }

    /// `~/.orbit` and `~/.orbit/receipt` are the agent user's (`0700`), not root's; the files are too.
    #[test]
    fn the_orbit_folders_and_files_belong_to_the_agent_user() {
        let (fake, local) = guest();
        install_with(&local, "p", "task-1", &files(), &no_command, deadline()).unwrap();
        // Run again, as a retried create does: nothing changes.
        install_with(&local, "p", "task-1", &files(), &no_command, deadline()).unwrap();

        for folder in [".orbit", ".orbit/receipt"] {
            assert_eq!(owner(&fake, folder), agent(0o700), "{folder}");
        }
        assert_eq!(
            fake.guest_file(&url(&format!("{HOME}/.orbit/receipt/SKILL.md"))),
            Some((agent(0o600), b"skill".to_vec()))
        );
        assert_eq!(owner(&fake, ".orbit/orbit-receipt"), agent(0o700));
    }

    /// A later turn replaces the file whose bytes or mode changed and writes nothing else.
    #[test]
    fn a_sync_replaces_only_the_file_that_differs() {
        let (fake, local) = guest();
        // The paths this sync wrote or deleted.
        let sync = |files: &[AgentHomeFile]| {
            let before = fake.calls().len();
            install_with(&local, "p", "task-1", files, &no_command, deadline()).unwrap();
            fake.calls()[before..]
                .iter()
                .filter(|call| !matches!(call.method.as_str(), "GET" | "HEAD"))
                .map(|call| call.target.clone())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let [skill, helper] = [".orbit/receipt/SKILL.md", ".orbit/orbit-receipt"]
            .map(|path| url(&format!("{HOME}/{path}")));
        let mut files = files();
        assert!(sync(&files).is_superset(&[skill.clone(), helper.clone()].into()));
        assert_eq!(sync(&files), [].into());

        files[1].content = "#!/usr/bin/env python3\n# finding_outcomes\n".into();
        assert_eq!(sync(&files), [helper.clone()].into());
        assert_eq!(
            fake.guest_file(&helper),
            Some((agent(0o700), files[1].content.clone().into_bytes()))
        );

        files[0].executable = true;
        assert_eq!(sync(&files), [skill].into());
        assert_eq!(owner(&fake, ".orbit/receipt/SKILL.md"), agent(0o700));
    }

    /// A link in the place of a file is refused, and its target keeps its bytes.
    #[test]
    fn a_linked_file_is_refused() {
        let (fake, local) = guest();
        install_with(
            &local,
            "p",
            "task-1",
            &files()[..1],
            &no_command,
            deadline(),
        )
        .unwrap();
        local
            .make_symlink(
                at("/home/agent/.orbit/orbit-receipt"),
                "/etc/target",
                deadline(),
            )
            .unwrap();
        let error =
            install_with(&local, "p", "task-1", &files(), &no_command, deadline()).unwrap_err();
        assert_eq!(
            error,
            "file.ensure_failed: destination is not a regular file"
        );
        assert!(fake.guest_file(&url("/etc/target")).is_none());
    }

    #[test]
    fn a_sync_refuses_a_path_outside_orbit_before_it_reaches_incus() {
        let mut files = files();
        files[1].path = ".ssh/authorized_keys".into();
        files[1].content = "synthetic-canary".into();
        let error = sync("p", "task-1", &files, deadline()).unwrap_err();
        assert_eq!(error, "agent bootstrap paths must be relative to ~/.orbit");
    }

    /// An existing root-owned `~/.orbit` becomes the agent user's: `chown -h` as root, then `chmod` as the agent user.
    #[test]
    fn an_existing_root_owned_orbit_folder_is_handed_to_the_agent_user() {
        let (fake, local) = guest();
        let closed = FileOwner {
            mode: 0o700,
            ..ROOT
        };
        local
            .make_dir(at("/home/agent/.orbit"), closed, deadline())
            .unwrap();
        let commands = Mutex::new(Vec::new());
        let run = |uid: u32, argv: &[&str]| {
            commands.lock().unwrap().push((
                uid,
                argv.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
            ));
            // What the two commands do to the folder, which the fake's file API keeps otherwise.
            if argv[0] == "/bin/chmod" {
                local.delete_file(at(argv[3]), deadline()).unwrap();
                local.make_dir(at(argv[3]), AGENT_DIR, deadline()).unwrap();
            }
            Ok(())
        };
        install_with(&local, "p", "task-1", &files(), &run, deadline()).unwrap();

        let folder = "/home/agent/.orbit".to_owned();
        let owner_arg = format!("{AGENT_UID}:{AGENT_UID}");
        assert_eq!(
            *commands.lock().unwrap(),
            [
                (
                    0,
                    vec![
                        "/bin/chown".into(),
                        "-h".into(),
                        "--".into(),
                        owner_arg,
                        folder.clone()
                    ]
                ),
                (
                    AGENT_UID,
                    vec!["/bin/chmod".into(), "0700".into(), "--".into(), folder]
                ),
            ]
        );
        assert_eq!(owner(&fake, ".orbit"), agent(0o700));
        assert_eq!(owner(&fake, ".orbit/receipt"), agent(0o700));
    }

    /// A link at `~/.orbit` is refused before anything is written through it.
    #[test]
    fn a_linked_orbit_folder_is_refused() {
        let (fake, local) = guest();
        local
            .make_symlink(at("/home/agent/.orbit"), "/etc", deadline())
            .unwrap();
        let error =
            install_with(&local, "p", "task-1", &files(), &no_command, deadline()).unwrap_err();
        assert_eq!(error, "file.ensure_failed: /home/agent/.orbit is a link");
        assert!(fake.guest_file(&url("/etc/receipt")).is_none());
        assert!(fake.guest_file(&url("/etc/orbit-receipt")).is_none());
    }
}
