//! Project lookup for server workflows, and the project of an Orbit Instance's checkout.
use std::path::Path;

use conn_engine::ProjectConfig;
use serde_json::Value;

/// Where Orbit puts an Instance's checkout: in a container, and in a Mac VM guest. The Orbit
/// Agent names the project by these exact paths.
pub(crate) const INSTANCE_WORKSPACES: [&str; 2] = ["/srv/workspace", "/Users/Shared/srv/workspace"];

/// The checkout of the Orbit Instance this server runs in, as a project the engine adds when it
/// opens; the engine leaves a folder alone that a row already has, a deleted one too. `None`
/// outside an Orbit Instance (`descriptor` has no `orbitInstance`) or without a checkout.
/// Reads the file system: call it off the runtime thread.
pub(crate) fn instance_workspace(descriptor: &Value, folders: &[&str]) -> Option<ProjectConfig> {
    let instance = descriptor
        .get("orbitInstance")
        .filter(|instance| instance.is_object())?;
    let root = folders.iter().find(|folder| Path::new(folder).is_dir())?;
    let title = ["projectName", "projectSlug"]
        .into_iter()
        .find_map(|key| instance[key].as_str())
        .unwrap_or("workspace");
    Some(ProjectConfig {
        title: title.to_owned(),
        workspace_root: (*root).to_owned(),
    })
}

pub(crate) async fn resolve(
    engine: &dyn conn_engine::Engine,
    cwd: &str,
    thread: Option<&str>,
    explicit: Option<&str>,
) -> Option<Value> {
    let thread_project = if let Some(thread) = thread {
        engine
            .get_thread_projection(thread.into())
            .await
            .ok()
            .and_then(|p| {
                p.pointer("/thread/projectId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
    } else {
        None
    };
    let id = thread_project.as_deref().or(explicit);
    let projects = engine.projects_snapshot().await.ok()?;
    projects
        .iter()
        .find(|p| {
            p.get("deletedAt").is_none_or(Value::is_null)
                && match id {
                    Some(id) => p.get("id").and_then(Value::as_str) == Some(id),
                    None => p.get("workspaceRoot").and_then(Value::as_str) == Some(cwd),
                }
        })
        .cloned()
}

#[cfg(test)]
mod tests {
    use conn_engine::{Engine, EngineConfig, SqliteEngine};
    use serde_json::json;

    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn an_orbit_instance_registers_its_checkout_once() {
        assert_eq!(
            SqliteEngine::project_id_for(INSTANCE_WORKSPACES[0]),
            "project:697001a97dde0d09"
        );
        let dir = std::env::temp_dir().join(format!("conn-workspace-{}", conn_support::uuid_v4()));
        let checkout = dir.join("workspace");
        std::fs::create_dir_all(&checkout).unwrap();
        let checkout = checkout.to_string_lossy().into_owned();
        let missing = dir.join("missing").to_string_lossy().into_owned();
        let folders = [missing.as_str(), checkout.as_str()];
        let instance =
            json!({"orbitInstance": {"projectId": 7, "instanceId": 41, "projectSlug": "acme"}});

        assert!(instance_workspace(&json!({}), &folders).is_none());
        assert!(instance_workspace(&instance, &[&missing]).is_none());
        let open = || {
            let mut config = EngineConfig::new(dir.join("engine.sqlite"));
            config.projects = instance_workspace(&instance, &folders)
                .into_iter()
                .collect();
            SqliteEngine::open(config).unwrap()
        };
        for _ in 0..2 {
            let engine = open();
            let projects = engine.projects_snapshot().await.unwrap();
            let rows: Vec<_> = projects
                .iter()
                .filter(|project| project["workspaceRoot"] == checkout.as_str())
                .collect();
            assert_eq!(rows.len(), 1, "{projects:?}");
            assert_eq!(rows[0]["id"], SqliteEngine::project_id_for(&checkout));
            assert_eq!(rows[0]["title"], "acme");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
