//! Persisted active workspace filter hygiene (`active-workspace.json`).
//!
//! With the far-left `54px` Orbit workspace rail removed, any persisted Orbit workspace ID in
//! `active-workspace.json` is ignored and cleared on load so users are never stranded on a hidden
//! workspace filter.

use std::path::Path;

use conn_desktop::orbit::OrbitWorkspace;

/// Where the selected workspace was kept between launches (`activeWorkspaceId`).
fn active_workspace_path() -> Option<std::path::PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(
        conn_desktop::orbit::OrbitSessionStore::default_path()?
            .parent()?
            .join("active-workspace.json"),
    )
}

/// Ignores and clears any persisted Orbit workspace ID in `active-workspace.json` on load so
/// users cannot be stranded on a hidden workspace filter after removing the rail.
pub(super) fn saved_active_workspace(workspaces: &[OrbitWorkspace]) -> Option<String> {
    let path = active_workspace_path()?;
    clear_persisted_orbit_workspace_at(&path, workspaces)
}

fn write_active_workspace_at(path: &Path, active: Option<&str>) {
    let json = serde_json::json!({ "activeWorkspaceId": active }).to_string();
    let write = || -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, path)
    };
    if let Err(err) = write() {
        eprintln!("workspaces: could not keep the selection: {err}");
    }
}

/// Reads `path`, clears any persisted Orbit workspace ID (writing `{"activeWorkspaceId":null}`),
/// and always returns `None` so launch starts unfiltered.
pub(crate) fn clear_persisted_orbit_workspace_at(
    path: &Path,
    _workspaces: &[OrbitWorkspace],
) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    if value
        .get("activeWorkspaceId")
        .and_then(serde_json::Value::as_str)
        .is_some()
    {
        write_active_workspace_at(path, None);
    }
    None
}

/// Keeps the selected project filter (`None`: all projects).
pub(super) fn save_active_workspace(active: Option<&str>) {
    let Some(path) = active_workspace_path() else {
        return;
    };
    write_active_workspace_at(&path, active);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_orbit_workspace_is_ignored_and_cleared_on_load() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("active-workspace.json");
        std::fs::write(&path, r#"{"activeWorkspaceId":"ws-orbit-1"}"#).expect("seed file");
        let workspaces = vec![OrbitWorkspace {
            id: "ws-orbit-1".to_owned(),
            name: "Orbit".to_owned(),
            color: "#3b82f6".to_owned(),
            icon: None,
            image: None,
            project_refs: Vec::new(),
            project_keys: Vec::new(),
        }];

        let loaded = clear_persisted_orbit_workspace_at(&path, &workspaces);
        assert_eq!(loaded, None, "persisted Orbit workspace ID must be ignored");

        let persisted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read cleared file"))
                .expect("valid json");
        assert_eq!(
            persisted.get("activeWorkspaceId"),
            Some(&serde_json::Value::Null),
            "persisted Orbit workspace ID must be cleared on disk"
        );
    }
}
