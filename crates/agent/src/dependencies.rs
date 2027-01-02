//! Shared workspace scan used by the agent's typed dependency RPC.

use std::time::Instant;

use orbit_git::{At, Committed, NodeSystem};
use orbit_proto::dependencies::{
    Head, Installed, Inventory, Lockfile, MAX_LOCKFILE_BYTES, Manifest, Observed,
};

/// Where the checkout is whose Git folder `read` reads files of. `None` when that does not tell, as in a linked worktree.
pub fn head(read: impl Fn(&str) -> Option<Vec<u8>>) -> Option<Head> {
    let text = |path: &str| String::from_utf8(read(path)?).ok();
    let commit = |text: &str| {
        let text = text.trim_end();
        let hex = |byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        (matches!(text.len(), 40 | 64) && text.bytes().all(hex)).then(|| text.to_owned())
    };
    let head = text("HEAD")?;
    let Some(name) = head.trim_end().strip_prefix("ref: ") else {
        return Some(Head {
            commit: commit(&head)?,
            branch: None,
        });
    };
    let branch = name.strip_prefix("refs/heads/")?;
    if branch
        .split('/')
        .any(|part| matches!(part, "" | "." | ".."))
    {
        return None;
    }
    let loose = text(name).and_then(|text| commit(&text));
    let packed = || {
        let packed = text("packed-refs")?;
        let mut lines = packed.lines().filter_map(|line| line.split_once(' '));
        commit(lines.find(|(_, of)| *of == name)?.0)
    };
    Some(Head {
        commit: loose.or_else(packed)?,
        branch: Some(branch.to_owned()),
    })
}

/// Reads the lockfiles of the commit `head` from the first of `repositories` that has it: a path on the node, or a work tree in a
/// guest. Edits that are not committed do not count, whether they change a lockfile, add one or remove one.
///
/// Whether the checkout can be used (`dependencies.checkout_unusable`) is decided before any lockfile is read, and never by what one
/// has: the Hub may look elsewhere then.
pub fn committed(
    repositories: &[(&str, Option<&At>)],
    head: Head,
    branch: &str,
    deadline: Instant,
) -> Result<Inventory, String> {
    if head.branch.as_deref() != Some(branch) {
        return Err("dependencies.checkout_unusable: the checkout is not on the branch".into());
    }
    let system = NodeSystem::new().until(deadline);
    let names = Lockfile::ALL.map(Lockfile::name);
    let read = |(path, guest): &(&str, Option<&At>)| {
        let limit = MAX_LOCKFILE_BYTES;
        orbit_git::committed_files(&system, path, *guest, &head.commit, &names, limit)
            .ok()
            .flatten()
    };
    let files = repositories.iter().find_map(read).ok_or(
        "dependencies.checkout_unusable: neither the node nor the running Instance has the checkout's commit",
    )?;
    let mut files = Lockfile::ALL.into_iter().zip(files);
    let mut inventory = scan(|file| {
        let entry = files
            .find(|(of, _)| *of == file)
            .and_then(|(_, entry)| entry);
        match entry {
            None => Ok(None),
            Some(Committed::File(bytes)) => Ok(Some(bytes)),
            Some(Committed::TooLarge) => Err(format!(
                "dependencies.lockfile_invalid: {} exceeds the lockfile size limit",
                file.name()
            )),
            Some(Committed::Other) => Err(format!(
                "dependencies.lockfile_invalid: {} is not a regular file",
                file.name()
            )),
            Some(Committed::Unreadable) => Err(format!(
                "dependencies.lockfile_unreadable: could not read {}",
                file.name()
            )),
        }
    })?;
    inventory.head = Some(head);
    Ok(inventory)
}

/// The commit that a workspace is at, by its checkout or the stamp of a release without one. `read` reads a file under it.
fn revision(read: impl Fn(&str) -> Option<Vec<u8>>) -> Option<String> {
    if let Some(head) = head(|path| read(&format!(".git/{path}"))) {
        return Some(head.commit);
    }
    let stamp = String::from_utf8(read(".orbit-release")?).ok()?;
    let commit = stamp
        .lines()
        .find_map(|line| line.strip_prefix("commit="))?;
    let hex = |byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    (matches!(commit.len(), 40 | 64) && commit.bytes().all(hex)).then(|| commit.to_owned())
}

/// Has `scan` read the lockfiles of a workspace, and adds what else it tells of the Instance: its commit, the `release` that it is,
/// and what is installed. What cannot be read of that stays unknown and refuses nothing. `read` tells a file that is not there with
/// [`std::io::ErrorKind::NotFound`], and any other error means that it can be.
///
/// A workspace that goes to another commit meanwhile is refused, as its files can be of both.
pub fn observe(
    release: Option<String>,
    read: impl Fn(&str) -> std::io::Result<Vec<u8>>,
    scan: impl FnOnce() -> Result<Inventory, String>,
) -> Result<Inventory, String> {
    let text = |path: &str| read(path).ok();
    let commit = revision(text);
    let mut inventory = scan()?;
    // Also of one without its lockfile: a deployment can remove that and keep what was installed.
    let mut installed = Vec::new();
    let mut absent = Vec::new();
    let mut gone: Vec<String> = Vec::new();
    let is_missing = |error: &std::io::Error| error.kind() == std::io::ErrorKind::NotFound;
    for manifest in Manifest::ALL {
        match read(manifest.path()) {
            Ok(record) => {
                let packages = manifest.parse(&record);
                installed.extend(packages.map(|all| Installed::of(manifest, &inventory, all)));
            }
            Err(error) if is_missing(&error) => {
                absent.push(manifest.path().to_owned());
                // A folder is no file, so one that is there cannot be read either.
                let folder = manifest.folder();
                let is_gone = read(folder).is_err_and(|error| is_missing(&error));
                if is_gone && !gone.iter().any(|known| known == folder) {
                    gone.push(folder.to_owned());
                }
            }
            Err(_) => {}
        }
    }
    if revision(text) != commit {
        return Err(
            "dependencies.checkout_unusable: the workspace went to another commit during the scan"
                .into(),
        );
    }
    inventory.observed = Some(Observed {
        commit,
        release,
        installed,
        absent,
        gone,
    });
    Ok(inventory.bounded())
}

/// Reads and parses the supported files at the checkout root. The reader distinguishes absent
/// files from failed reads and bounds the amount it reads from each file.
pub fn scan(
    mut read: impl FnMut(Lockfile) -> Result<Option<Vec<u8>>, String>,
) -> Result<Inventory, String> {
    let mut files = Vec::new();
    for file in Lockfile::ALL {
        if let Some(preferred) = file.preferred()
            && files.iter().any(|(present, _)| *present == preferred)
        {
            continue;
        }
        if let Some(bytes) = read(file)? {
            let packages = file
                .parse(&bytes)
                .map_err(|error| format!("dependencies.lockfile_invalid: {error}"))?;
            files.push((file, packages));
        }
    }
    let inventory = Inventory::from_lockfiles(files);
    if !inventory.fits_reply() {
        return Err(
            "dependencies.inventory_too_large: the workspace inventory exceeds the reply limit"
                .into(),
        );
    }
    Ok(inventory)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checkout_tells_its_branch_and_commit() {
        let (old, new) = ("1".repeat(40), "a".repeat(40));
        let packed = format!(
            "# pack-refs with: peeled\n{old} refs/heads/main\n{old} refs/heads/feature/x\n^{new}\n"
        );
        let at = |files: &[(&str, String)]| {
            head(|path| {
                let file = files.iter().find(|(name, _)| *name == path)?;
                Some(file.1.clone().into_bytes())
            })
            .map(|head| (head.commit, head.branch))
        };
        let on = |branch: &str| ("HEAD", format!("ref: refs/heads/{branch}\n"));
        let packed = ("packed-refs", packed);
        // A loose ref is newer than a packed one.
        assert_eq!(
            at(&[
                on("main"),
                ("refs/heads/main", format!("{new}\n")),
                packed.clone()
            ]),
            Some((new.clone(), Some("main".into())))
        );
        assert_eq!(
            at(&[on("feature/x"), packed.clone()]),
            Some((old, Some("feature/x".into())))
        );
        assert_eq!(
            at(&[("HEAD", format!("{new}\n"))]),
            Some((new.clone(), None))
        );
        for unknown in [
            vec![],
            vec![on("gone"), packed.clone()],
            vec![on("../../secret"), ("refs/heads/../../secret", new.clone())],
            vec![("HEAD", "ref: refs/remotes/origin/main".into())],
            vec![("HEAD", "elsewhere".into())],
        ] {
            assert_eq!(at(&unknown), None, "{unknown:?}");
        }
    }

    fn git(at: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("/usr/bin/git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(at)
            .args([
                "-c",
                "user.name=Orbit test",
                "-c",
                "user.email=orbit@example.test",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn cargo(name: &str) -> String {
        format!(
            "version = 4\n[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        )
    }

    fn npm(name: &str) -> String {
        format!(
            r#"{{"lockfileVersion":3,"packages":{{"node_modules/{name}":{{"version":"1.0.0"}}}}}}"#
        )
    }

    #[test]
    fn the_committed_lockfiles_are_read_whatever_the_workspace_has() {
        let folder = tempfile::tempdir().unwrap();
        let folder = std::fs::canonicalize(folder.path()).unwrap();
        let (tree, mirror) = (folder.join("work"), folder.join("mirror.git"));
        std::fs::create_dir(&tree).unwrap();
        git(&tree, &["init", "-q", "-b", "main"]);
        std::fs::write(tree.join("Cargo.lock"), cargo("committed")).unwrap();
        std::fs::write(tree.join("package-lock.json"), npm("committed")).unwrap();
        git(&tree, &["add", "."]);
        git(&tree, &["commit", "-qm", "one"]);
        git(&folder, &["clone", "-q", "--bare", "work", "mirror.git"]);

        let paths = [&mirror, &tree].map(|path| path.to_str().unwrap().to_owned());
        let read = |repositories: &[&str]| {
            let repositories: Vec<_> = repositories.iter().map(|path| (*path, None)).collect();
            let head = head(|path| std::fs::read(tree.join(".git").join(path)).ok()).unwrap();
            let deadline = Instant::now() + std::time::Duration::from_secs(20);
            committed(&repositories, head, "main", deadline)
        };
        let names = |inventory: &Inventory| {
            let packages = inventory.packages.iter();
            packages
                .map(|package| package.name.clone())
                .collect::<Vec<_>>()
        };
        let both = [paths[0].as_str(), paths[1].as_str()];

        // One lockfile changed and staged, one removed, and one that would be preferred was added.
        std::fs::write(tree.join("Cargo.lock"), cargo("edited")).unwrap();
        git(&tree, &["add", "Cargo.lock"]);
        std::fs::remove_file(tree.join("package-lock.json")).unwrap();
        std::fs::write(tree.join("npm-shrinkwrap.json"), npm("added")).unwrap();
        let first = git(&tree, &["rev-parse", "HEAD"]);
        for repositories in [&both[..1], &both[1..], &both[..]] {
            let inventory = read(repositories).unwrap();
            assert_eq!(names(&inventory), ["committed", "committed"]);
            assert_eq!(inventory.lockfiles, ["Cargo.lock", "package-lock.json"]);
            let head = inventory.head.unwrap();
            assert_eq!(
                (head.commit, head.branch.as_deref()),
                (first.clone(), Some("main"))
            );
        }

        // Once it is committed it counts. The mirror does not have that commit, so the checkout itself tells.
        git(&tree, &["add", "-A"]);
        git(&tree, &["commit", "-qm", "two"]);
        let inventory = read(&both).unwrap();
        assert_eq!(names(&inventory), ["added", "edited"]);
        assert_eq!(inventory.lockfiles, ["Cargo.lock", "npm-shrinkwrap.json"]);
        assert_ne!(inventory.head.unwrap().commit, first);
        let unusable = read(&both[..1]).unwrap_err();
        assert!(
            unusable.starts_with("dependencies.checkout_unusable: "),
            "{unusable}"
        );

        // The repository has the commit, so a file that cannot be read is no reason to look for the commit elsewhere.
        let blob = git(&tree, &["rev-parse", "HEAD:Cargo.lock"]);
        let object = tree.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
        let aside = folder.join("aside");
        std::fs::rename(&object, &aside).unwrap();
        let unreadable = read(&both).unwrap_err();
        assert!(
            unreadable.starts_with("dependencies.lockfile_unreadable: "),
            "{unreadable}"
        );
        std::fs::rename(&aside, &object).unwrap();

        // On another branch it does not matter what the lockfiles have, or whether anybody could read them.
        std::fs::write(tree.join("Cargo.lock"), "no lockfile").unwrap();
        git(&tree, &["commit", "-qam", "invalid"]);
        let invalid = read(&both).unwrap_err();
        assert!(
            invalid.starts_with("dependencies.lockfile_invalid: "),
            "{invalid}"
        );
        git(&tree, &["checkout", "-q", "-b", "feature"]);
        let elsewhere = read(&both).unwrap_err();
        assert!(
            elsewhere.starts_with("dependencies.checkout_unusable: "),
            "{elsewhere}"
        );
        git(&tree, &["checkout", "-q", "main"]);

        // A link is no lockfile, wherever it leads.
        std::fs::remove_file(tree.join("Cargo.lock")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", tree.join("Cargo.lock")).unwrap();
        git(&tree, &["add", "-A"]);
        git(&tree, &["commit", "-qm", "three"]);
        let refused = read(&both).unwrap_err();
        assert!(
            refused.starts_with("dependencies.lockfile_invalid: "),
            "{refused}"
        );
    }

    /// A workspace is read as it is, and says itself which release it is.
    #[test]
    fn a_workspace_tells_its_release_and_what_is_installed() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let read = |path: &str| std::fs::read(root.join(path));
        let lockfiles = || scan(|file| Ok(read(file.name()).ok()));
        let scanned =
            |release: Option<&str>| observe(release.map(str::to_owned), read, lockfiles).unwrap();
        write("Cargo.lock", &cargo("locked"));
        write("package-lock.json", &npm("locked"));

        // Nothing tells the commit or what is installed, and the lockfiles do not stand in for it.
        let observed = scanned(None).observed.unwrap();
        let absent = Manifest::ALL.map(|manifest| manifest.path().to_owned());
        let nothing = Observed {
            absent: absent.into(),
            gone: vec!["vendor".into(), "node_modules".into()],
            ..Observed::default()
        };
        assert_eq!(observed, nothing);

        // A release without a checkout has a stamp, and its npm left a record of something else.
        let (stamped, commit) = ("1".repeat(40), "a".repeat(40));
        write(
            ".orbit-release",
            &format!("commit={stamped}\ninstance_id=7\n"),
        );
        write("node_modules/.package-lock.json", &npm("installed"));
        let inventory = scanned(Some("instance-7-fixture"));
        assert_eq!(inventory.packages.len(), 2);
        let observed = inventory.observed.unwrap();
        assert_eq!(observed.commit, Some(stamped));
        assert_eq!(observed.release.as_deref(), Some("instance-7-fixture"));
        let [installed] = &*observed.installed else {
            panic!("{observed:?}")
        };
        assert_eq!(installed.missing[0].name, "locked");
        assert_eq!(installed.extra[0].name, "installed");
        let others = [
            "vendor/composer/installed.json",
            "node_modules/.pnpm/lock.yaml",
        ];
        assert_eq!(observed.absent, others);

        // A checkout counts before a stamp. A record that cannot be read tells nothing.
        write(".git/HEAD", &format!("{commit}\n"));
        write("node_modules/.package-lock.json", "synthetic-secret");
        let observed = scanned(None).observed.unwrap();
        assert_eq!(
            (observed.commit, observed.installed),
            (Some(commit), vec![])
        );
        // It is there all the same, and so is one that the node could not get.
        assert_eq!(observed.absent, others);
        // Its folder can be there without any record, and then has packages that nobody tells of.
        assert_eq!(observed.gone, ["vendor"]);
        std::fs::remove_file(root.join("node_modules/.package-lock.json")).unwrap();
        write("node_modules/installed/package.json", "{}");
        let unrecorded = scanned(None).observed.unwrap();
        assert_eq!(
            unrecorded.absent,
            Manifest::ALL.map(|manifest| manifest.path().to_owned())
        );
        assert_eq!(unrecorded.gone, ["vendor"]);
        write("node_modules/.package-lock.json", "synthetic-secret");
        let failing = |path: &str| {
            if path == Manifest::Pnpm.path() || path == "vendor" {
                return Err(std::io::Error::other("synthetic: no answer"));
            }
            read(path)
        };
        let observed = observe(None, failing, lockfiles).unwrap().observed.unwrap();
        assert_eq!(observed.absent, [Manifest::Composer.path()]);
        assert!(observed.gone.is_empty());

        // Files from before and after a deployment are of neither.
        let moved = observe(None, read, || {
            write(".git/HEAD", &format!("{}\n", "b".repeat(40)));
            lockfiles()
        })
        .unwrap_err();
        assert!(
            moved.starts_with("dependencies.checkout_unusable: "),
            "{moved}"
        );
    }

    /// A release can lose its lockfile and keep what was installed from it.
    #[test]
    fn what_is_installed_is_told_also_without_its_lockfile() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let read = |path: &str| std::fs::read(root.join(path));
        let observe = || observe(None, read, || scan(|file| Ok(read(file.name()).ok()))).unwrap();
        write("Cargo.lock", &cargo("locked"));
        write(
            "vendor/composer/installed.json",
            r#"{"packages":[{"name":"acme/installed","version":"1.0.0"}]}"#,
        );
        write("node_modules/.package-lock.json", &npm("installed"));
        write("node_modules/.pnpm/lock.yaml", "synthetic: [");
        let inventory = observe();
        // The lockfiles alone decide what is locked.
        assert_eq!(inventory.lockfiles, ["Cargo.lock"]);
        assert_eq!(inventory.packages.len(), 1);
        let installed = inventory.observed.unwrap().installed;
        let told: Vec<_> = installed
            .iter()
            .map(|of| (of.extra[0].name.as_str(), of.missing.len()))
            .collect();
        assert_eq!(told, [("acme/installed", 0), ("installed", 0)]);

        // A record that is gone tells nothing, and neither does that of another package manager.
        std::fs::remove_dir_all(root.join("vendor")).unwrap();
        write(
            "composer.lock",
            r#"{"packages":[{"name":"acme/locked","version":"1.0.0"}]}"#,
        );
        let inventory = observe();
        assert_eq!(inventory.lockfiles, ["Cargo.lock", "composer.lock"]);
        assert_eq!(inventory.observed.unwrap().installed.len(), 1);
    }
}
