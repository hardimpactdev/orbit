//! Projects this server knows only through a folder-bound thread (Phase 7D-8c).
//!
//! A thread bound to its own folder works there with or without a project row
//! ([`conn_engine::directory::resolve_with`]). Tools that once needed the row admit such a
//! thread, and its project id, only while the thread is live and its folder passes its disk
//! check ([`conn_engine::directory::verify_folder`]). An id that only a caller names, an
//! unbound thread, a deleted or archived thread, or a folder that is gone or moved admits
//! nothing. A removed project's row (`deletedAt`) still counts as a row, so its tombstone keeps
//! its threads out. Nothing here makes a project row or a project script.

use std::collections::HashSet;

use conn_engine::directory;
use serde_json::Value;

/// Whether the shell holds any row for `project_id`, a removed one included.
pub(super) fn has_row(shell: &Value, project_id: &Value) -> bool {
    shell["projects"]
        .as_array()
        .is_some_and(|projects| projects.iter().any(|p| p["id"] == *project_id))
}

/// The ids of `threads` that are live (not deleted, not archived), bound to a well-formed
/// folder, and whose folder passes its disk check now. One blocking pass checks them all.
pub(super) async fn verified_bound<'a>(
    threads: impl IntoIterator<Item = &'a Value>,
) -> HashSet<String> {
    let bound: Vec<(String, String)> = threads
        .into_iter()
        .filter(|t| t["deletedAt"].is_null() && t["archivedAt"].is_null())
        .filter_map(|t| {
            let folder = directory::resolve(t, None).ok()?.folder()?.to_owned();
            Some((t["id"].as_str()?.to_owned(), folder))
        })
        .collect();
    if bound.is_empty() {
        return HashSet::new();
    }
    tokio::task::spawn_blocking(move || {
        bound
            .into_iter()
            .filter(|(_, folder)| directory::verify_folder(folder).is_ok())
            .map(|(id, _)| id)
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// The shell's threads of projects with no row at all that [`verified_bound`] admits.
pub(super) async fn verified_rowless_threads(shell: &Value) -> HashSet<String> {
    let rowless = shell["threads"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| !has_row(shell, &t["projectId"]));
    verified_bound(rowless).await
}

/// Whether `project_id` has no row but a live thread of it is bound to a folder that passes
/// its disk check.
pub(super) async fn known_without_row(shell: &Value, project_id: &str) -> bool {
    let id = Value::from(project_id);
    if project_id.is_empty() || has_row(shell, &id) {
        return false;
    }
    let of_project = shell["threads"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["projectId"] == id);
    !verified_bound(of_project).await.is_empty()
}
