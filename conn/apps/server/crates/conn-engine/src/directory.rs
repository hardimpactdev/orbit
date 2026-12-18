//! The one place that says where a thread works.
//!
//! A thread works in one of three directories:
//!
//! - its project's root (no `worktreePath`, no `folderPath`),
//! - its managed worktree (`worktreePath`), which the server owns and may restore,
//! - its own folder (`folderPath`), which the server never creates, restores, owns or
//!   replaces with the project root.
//!
//! A missing or null `folderPath` is the legacy record. A bound record holds the canonical
//! absolute UTF-8 path of an existing directory. Every use checks the path again
//! ([`verify_folder`]): the folder must still be a directory, readable, and must resolve to
//! exactly the stored path, so a symlink swapped in its place, or a moved folder, stops the
//! use. Nothing here creates a file or a directory.
//!
//! A launch picks the folder through [`canonical_destination`]: it checks the path the
//! caller gave and returns the canonical path that the thread then stores.

use std::path::{Component, Path};

use serde_json::Value;

use crate::ThreadWorktree;

/// The stored field that binds a thread to its own folder.
pub const FOLDER_FIELD: &str = "folderPath";

/// The engine's own `thread.create` key for a thread that starts bound to a folder it has
/// checked (an `existing_folder` launch or a batch child of a bound thread). No contract
/// type carries it, so a client's typed command cannot set it.
pub(crate) const LAUNCH_FOLDER: &str = "launchFolder";

/// Where a thread works.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadDirectory {
    /// The project's root; `None` when the project is unknown.
    Project(Option<String>),
    /// A managed worktree the server owns.
    Worktree(ThreadWorktree),
    /// The thread's own folder: its canonical absolute path.
    Folder(String),
}

impl ThreadDirectory {
    /// The directory a provider or tool starts in.
    pub fn cwd(&self) -> Option<&str> {
        match self {
            Self::Project(root) => root.as_deref(),
            Self::Worktree(worktree) => Some(&worktree.worktree_path),
            Self::Folder(path) => Some(path),
        }
    }

    /// The bound folder, if the thread has one.
    pub fn folder(&self) -> Option<&str> {
        match self {
            Self::Folder(path) => Some(path),
            _ => None,
        }
    }
}

/// Whether a stored thread (or its shell row) carries a folder binding, valid or not.
pub fn is_bound(thread: &Value) -> bool {
    thread
        .get(FOLDER_FIELD)
        .is_some_and(|value| !value.is_null())
}

/// Where `thread` works, from its stored record alone (no filesystem access). A bound
/// record must be well formed: an absolute, normalized UTF-8 path, without a managed
/// checkout beside it. Use [`verify_folder`] before the folder is used.
pub fn resolve(thread: &Value, project_root: Option<String>) -> Result<ThreadDirectory, String> {
    match thread.get(FOLDER_FIELD) {
        None | Some(Value::Null) => {}
        Some(Value::String(path)) => {
            if !thread["worktreePath"].is_null() {
                return Err(format!(
                    "This thread is bound to the folder {path} and also names a managed \
                     worktree. Conn will not choose between them."
                ));
            }
            check_form(path)?;
            return Ok(ThreadDirectory::Folder(path.clone()));
        }
        Some(_) => {
            return Err("This thread's folder binding has an unsupported type. \
                 Conn will not start it anywhere else."
                .to_owned());
        }
    }
    Ok(match thread["worktreePath"].as_str() {
        Some(path) => ThreadDirectory::Worktree(ThreadWorktree {
            worktree_path: path.to_owned(),
            branch: thread["branch"].as_str().map(str::to_owned),
            project_root,
        }),
        None => ThreadDirectory::Project(project_root),
    })
}

/// The stored path's form: absolute, normalized, no `.` or `..`, no empty part.
fn check_form(path: &str) -> Result<(), String> {
    let refuse = |why: &str| {
        Err(format!(
            "This thread's folder binding is not valid ({why}). Conn will not start it anywhere else."
        ))
    };
    if path.is_empty() {
        return refuse("the path is empty");
    }
    if path.contains('\0') {
        return refuse("the path holds a NUL byte");
    }
    let parsed = Path::new(path);
    if !parsed.is_absolute() {
        return refuse("the path is not absolute");
    }
    let mut rebuilt = std::path::PathBuf::new();
    for component in parsed.components() {
        match component {
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                rebuilt.push(component);
            }
            Component::CurDir | Component::ParentDir => {
                return refuse("the path holds . or ..");
            }
        }
    }
    if rebuilt.as_os_str() != parsed.as_os_str() {
        return refuse("the path is not in canonical form");
    }
    Ok(())
}

/// Checks a bound folder on disk, without changing it: it resolves to exactly `path`, is a
/// directory, and can be listed. Blocking: call it off the runtime thread.
pub fn verify_folder(path: &str) -> Result<(), String> {
    check_form(path)?;
    let gone = |why: &str| {
        Err(format!(
            "This thread's folder {path} {why}. Restore the folder at this path before \
             retrying; Conn will not recreate it or start the thread anywhere else."
        ))
    };
    let canonical = match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return gone("no longer exists"),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return gone("is not accessible");
        }
        Err(_) => return gone("cannot be resolved"),
    };
    let Some(canonical) = canonical.to_str() else {
        return gone("resolves to a path that is not valid UTF-8");
    };
    if canonical != path {
        return gone("now resolves to another path (moved, or replaced by a link)");
    }
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return gone("is not a directory"),
        Err(_) => return gone("is not accessible"),
    }
    if std::fs::read_dir(path).is_err() {
        return gone("is not accessible");
    }
    // Listing needs read permission, entering needs search permission: a path through the
    // folder resolves only when a process may enter it, as a provider must.
    if std::fs::metadata(Path::new(path).join(".")).is_err() {
        return gone("is not accessible");
    }
    Ok(())
}

/// [`verify_folder`] on a blocking thread.
pub async fn verify_folder_async(path: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || verify_folder(&path))
        .await
        .unwrap_or_else(|_| Err("The folder check stopped.".to_owned()))
}

/// The refusal when a server has not turned on launching a thread in an existing folder.
pub const FOLDER_LAUNCH_OFF: &str =
    "Launching a thread in an existing folder is turned off on this server.";

/// A launch refusal for `path`, as the caller gave it. It ends with what Conn does not do.
fn refuse_destination(path: &str, why: &str) -> String {
    let shown = if path.is_empty() {
        "(empty)".to_owned()
    } else {
        path.replace('\0', "\\0")
    };
    format!("The folder {shown} {why}. Conn creates no folder and starts no thread.")
}

/// Checks the folder a launch asks for and returns the path to store. The path must be
/// absolute and name an existing, readable directory. A trailing separator is accepted and
/// dropped, `..` is resolved, and a symlink resolves to its target directory: the returned
/// canonical path is what the thread stores. It creates nothing. Blocking: call it off the
/// runtime thread, or use [`canonical_destination_async`].
pub fn canonical_destination(path: &str) -> Result<String, String> {
    use std::io::ErrorKind;

    if path.is_empty() || !Path::new(path).is_absolute() {
        return Err(refuse_destination(path, "must be an absolute path"));
    }
    if path.contains('\0') {
        return Err(refuse_destination(path, "holds a NUL byte"));
    }
    let canonical = match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(e) => {
            let why = match e.kind() {
                ErrorKind::NotFound => "does not exist",
                ErrorKind::PermissionDenied => "is not accessible",
                ErrorKind::NotADirectory => "is not a directory",
                _ => "cannot be resolved",
            };
            return Err(refuse_destination(path, why));
        }
    };
    let Some(canonical) = canonical.to_str() else {
        return Err(refuse_destination(
            path,
            "resolves to a path that is not valid UTF-8",
        ));
    };
    match std::fs::metadata(canonical) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(refuse_destination(path, "is not a directory")),
        Err(_) => return Err(refuse_destination(path, "is not accessible")),
    }
    // Listing needs read permission and entering needs search permission; a provider must
    // do both.
    if std::fs::read_dir(canonical).is_err()
        || std::fs::metadata(Path::new(canonical).join(".")).is_err()
    {
        return Err(refuse_destination(path, "is not accessible"));
    }
    check_form(canonical)
        .and_then(|()| verify_folder(canonical))
        .map_err(|_| refuse_destination(path, "does not resolve to a stable folder path"))?;
    Ok(canonical.to_owned())
}

/// [`canonical_destination`] on a blocking thread.
pub async fn canonical_destination_async(path: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || canonical_destination(&path))
        .await
        .unwrap_or_else(|_| Err("The folder check stopped.".to_owned()))
}

/// The identity (device, inode) of the directory at `path`, on a blocking thread; `None` when
/// it cannot be read or the platform has none. A folder renamed away and made again at the same
/// path gets another identity.
pub async fn folder_identity_async(path: String) -> Option<(u64, u64)> {
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&path).ok().map(|m| (m.dev(), m.ino()))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None
        }
    })
    .await
    .ok()
    .flatten()
}

/// The bound folder `thread` works in, checked on disk; `None` for a thread without a binding.
/// A malformed binding, or a folder that is gone, unreadable or now resolves to another path
/// (moved, or replaced by a link), is an `Err` that names the folder: the caller refuses the
/// use and never falls back to a worktree, the project root, `$HOME` or `/`.
pub async fn bound_folder(thread: &Value) -> Result<Option<String>, String> {
    if !is_bound(thread) {
        return Ok(None);
    }
    let ThreadDirectory::Folder(path) = resolve(thread, None)? else {
        return Err("This thread's folder binding is not valid. \
             Conn will not start it anywhere else."
            .to_owned());
    };
    verify_folder_async(path.clone()).await?;
    Ok(Some(path))
}

/// The refusal for a consumer that does not serve bound threads yet (HTTP Files and
/// definitions, Phase 2G-7): it never falls back to the project root.
pub fn unsupported(what: &str) -> String {
    format!(
        "{what} is not available for a thread bound to its own folder yet. \
         Conn will not use the project root instead."
    )
}

/// `Err` with [`unsupported`] when `thread` carries a folder binding, valid or not.
pub fn refuse_bound(thread: &Value, what: &str) -> Result<(), String> {
    if is_bound(thread) {
        Err(unsupported(what))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_legacy_record_keeps_its_project_or_worktree() {
        let root = Some("/p".to_owned());
        assert_eq!(
            resolve(&json!({"worktreePath": null}), root.clone()),
            Ok(ThreadDirectory::Project(root.clone()))
        );
        assert_eq!(
            resolve(
                &json!({"worktreePath": null, "folderPath": null}),
                root.clone()
            ),
            Ok(ThreadDirectory::Project(root.clone()))
        );
        assert!(matches!(
            resolve(&json!({"worktreePath": "/w", "branch": "b"}), root),
            Ok(ThreadDirectory::Worktree(w)) if w.worktree_path == "/w"
        ));
    }

    #[test]
    fn a_malformed_binding_is_refused() {
        for bad in [
            json!(""),
            json!("relative/dir"),
            json!("/a/../b"),
            json!("/a/./b"),
            json!("/a//b"),
            json!("/a/b/"),
            json!("/a/\u{0}b"),
            json!(7),
            json!({"type": "folder", "path": "/a"}),
        ] {
            let thread = json!({"worktreePath": null, "folderPath": bad});
            assert!(resolve(&thread, Some("/p".into())).is_err(), "{thread}");
        }
        let both = json!({"worktreePath": "/w", "folderPath": "/a"});
        assert!(resolve(&both, None).is_err());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn bound_folder_checks_the_folder_on_disk() {
        let sandbox = Sandbox::new("bound");
        let dir = sandbox.mkdir("folder");
        let bind = |path: &str| json!({"worktreePath": null, "folderPath": path});
        assert_eq!(bound_folder(&json!({"worktreePath": "/w"})).await, Ok(None));
        assert_eq!(bound_folder(&bind(&dir)).await, Ok(Some(dir.clone())));
        assert!(
            bound_folder(&json!({"worktreePath": "/w", "folderPath": dir}))
                .await
                .is_err()
        );
        // Retargeted: moved away, a link to another folder in its place.
        let other = sandbox.mkdir("other");
        std::fs::rename(&dir, sandbox.path("moved")).unwrap();
        std::os::unix::fs::symlink(&other, &dir).unwrap();
        let retargeted = bound_folder(&bind(&dir)).await.unwrap_err();
        assert!(retargeted.contains("another path"), "{retargeted}");
        assert!(retargeted.contains(&dir), "{retargeted}");
        std::fs::remove_file(&dir).unwrap();
        let missing = bound_folder(&bind(&dir)).await.unwrap_err();
        assert!(missing.contains("no longer exists"), "{missing}");
        assert!(!std::path::Path::new(&dir).exists());
    }

    /// A unique temp folder (canonical path), removed when dropped.
    struct Sandbox(std::path::PathBuf);

    impl Sandbox {
        fn new(name: &str) -> Self {
            let raw = std::env::temp_dir()
                .join(format!("conn-destination-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&raw);
            std::fs::create_dir_all(&raw).expect("create sandbox");
            Self(std::fs::canonicalize(&raw).expect("canonical sandbox"))
        }

        fn path(&self, rest: &str) -> String {
            format!("{}/{rest}", self.0.display())
        }

        fn mkdir(&self, rest: &str) -> String {
            let path = self.path(rest);
            std::fs::create_dir_all(&path).expect("create dir");
            path
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const TAIL: &str = "Conn creates no folder and starts no thread.";

    fn assert_refused(result: Result<String, String>, path: &str, why: &str) {
        let message = result.expect_err("destination must be refused");
        assert!(message.contains(why), "{message}");
        assert!(message.contains(path.trim_end_matches('\0')), "{message}");
        assert!(message.ends_with(TAIL), "{message}");
    }

    #[test]
    fn destination_plain_dir_is_returned_canonical() {
        let sandbox = Sandbox::new("plain");
        let dir = sandbox.mkdir("a/b");
        assert_eq!(canonical_destination(&dir), Ok(dir.clone()));
        assert_eq!(verify_folder(&dir), Ok(()));
    }

    #[test]
    fn destination_strips_trailing_separators() {
        let sandbox = Sandbox::new("trailing");
        let dir = sandbox.mkdir("a/b");
        assert_eq!(canonical_destination(&format!("{dir}/")), Ok(dir.clone()));
        assert_eq!(canonical_destination(&format!("{dir}//")), Ok(dir));
    }

    #[test]
    fn destination_dot_dot_resolves_when_target_exists() {
        let sandbox = Sandbox::new("dotdot");
        sandbox.mkdir("x");
        let y = sandbox.mkdir("y");
        let via = sandbox.path("x/../y");
        assert_eq!(canonical_destination(&via), Ok(y));
        let missing = sandbox.path("x/../nope");
        assert_refused(canonical_destination(&missing), &missing, "does not exist");
    }

    #[cfg(unix)]
    #[test]
    fn destination_symlink_resolves_to_the_target() {
        let sandbox = Sandbox::new("symlink");
        let target = sandbox.mkdir("target");
        let link = sandbox.path("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert_eq!(canonical_destination(&link), Ok(target.clone()));
        assert_eq!(canonical_destination(&format!("{link}/")), Ok(target));
    }

    #[cfg(unix)]
    #[test]
    fn a_retargeted_link_cannot_move_a_stored_binding() {
        let sandbox = Sandbox::new("retarget");
        let first = sandbox.mkdir("first");
        let second = sandbox.mkdir("second");
        let link = sandbox.path("link");
        std::os::unix::fs::symlink(&first, &link).expect("symlink");
        let stored = canonical_destination(&link).expect("destination");
        assert_eq!(stored, first);

        // Pointing the link elsewhere leaves the stored target intact.
        std::fs::remove_file(&link).expect("remove link");
        std::os::unix::fs::symlink(&second, &link).expect("retarget");
        assert_eq!(verify_folder(&stored), Ok(()));

        // A binding stored at a path that a link later replaces is refused.
        let bound = sandbox.mkdir("bound");
        let stored = canonical_destination(&bound).expect("destination");
        std::fs::remove_dir(&bound).expect("remove bound");
        std::os::unix::fs::symlink(&second, &bound).expect("replace by link");
        let message = verify_folder(&stored).expect_err("a replaced folder must fail");
        assert!(
            message.contains("now resolves to another path"),
            "{message}"
        );
    }

    #[test]
    fn destination_refuses_a_regular_file() {
        let sandbox = Sandbox::new("file");
        let file = sandbox.path("note.txt");
        std::fs::write(&file, b"x").expect("write file");
        assert_refused(canonical_destination(&file), &file, "is not a directory");
        let slashed = format!("{file}/");
        assert_refused(
            canonical_destination(&slashed),
            &slashed,
            "is not a directory",
        );
    }

    #[test]
    fn destination_refuses_a_missing_path_and_creates_nothing() {
        let sandbox = Sandbox::new("missing");
        let missing = sandbox.path("a/b");
        assert_refused(canonical_destination(&missing), &missing, "does not exist");
        assert!(!Path::new(&missing).exists());
        assert!(!Path::new(&sandbox.path("a")).exists());
    }

    #[test]
    fn destination_refuses_relative_empty_and_nul_input() {
        assert_refused(
            canonical_destination(""),
            "(empty)",
            "must be an absolute path",
        );
        for relative in ["relative/dir", ".", "..", "./x", "~"] {
            assert_refused(
                canonical_destination(relative),
                relative,
                "must be an absolute path",
            );
        }
        let nul = "/tmp/a\0b";
        let message = canonical_destination(nul).expect_err("NUL must be refused");
        assert!(message.contains("NUL"), "{message}");
        assert!(!message.contains('\0'), "{message:?}");
        assert!(message.ends_with(TAIL), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn destination_refuses_an_unreadable_dir() {
        use std::os::unix::fs::PermissionsExt;

        /// Restores the mode so the sandbox can be removed, even when an assert fails.
        struct Restore(String);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        let sandbox = Sandbox::new("unreadable");
        let locked = sandbox.mkdir("locked");
        let _restore = Restore(locked.clone());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        if std::fs::read_dir(&locked).is_ok() {
            // Running as root: the mode does not stop the listing, so nothing to prove.
            return;
        }
        assert_refused(canonical_destination(&locked), &locked, "is not accessible");
    }

    /// A folder that can be listed but not entered (mode 0444) is refused at launch and on
    /// every later use.
    #[cfg(unix)]
    #[test]
    fn destination_refuses_a_dir_that_cannot_be_entered() {
        use std::os::unix::fs::PermissionsExt;

        struct Restore(String);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        let sandbox = Sandbox::new("no-search");
        let shut = sandbox.mkdir("shut");
        let stored = canonical_destination(&shut).expect("an open folder is accepted");
        let _restore = Restore(shut.clone());
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o444)).expect("chmod 444");
        if std::fs::metadata(Path::new(&shut).join(".")).is_ok() {
            // Running as root: the mode does not stop entering, so nothing to prove.
            return;
        }
        assert!(
            std::fs::read_dir(&shut).is_ok(),
            "the folder can still be listed"
        );
        assert_refused(canonical_destination(&shut), &shut, "is not accessible");
        let later = verify_folder(&stored).expect_err("a saved binding stops too");
        assert!(later.contains("is not accessible"), "{later}");
    }

    #[tokio::test]
    async fn the_async_destination_check_matches_the_blocking_one() {
        let sandbox = Sandbox::new("async");
        let dir = sandbox.mkdir("a");
        assert_eq!(
            canonical_destination_async(format!("{dir}/")).await,
            Ok(dir)
        );
        let missing = sandbox.path("nope");
        assert_refused(
            canonical_destination_async(missing.clone()).await,
            &missing,
            "does not exist",
        );
    }

    #[test]
    fn the_launch_switch_text_is_exact() {
        assert_eq!(
            FOLDER_LAUNCH_OFF,
            "Launching a thread in an existing folder is turned off on this server."
        );
    }
}
