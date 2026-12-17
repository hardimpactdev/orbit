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

use std::path::{Component, Path};

use serde_json::Value;

use crate::ThreadWorktree;

/// The stored field that binds a thread to its own folder.
pub const FOLDER_FIELD: &str = "folderPath";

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
    Ok(())
}

/// [`verify_folder`] on a blocking thread.
pub async fn verify_folder_async(path: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || verify_folder(&path))
        .await
        .unwrap_or_else(|_| Err("The folder check stopped.".to_owned()))
}

/// The refusal for a consumer that does not serve bound threads yet (terminals, Files,
/// definitions, panels): it never falls back to the project root.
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
}
