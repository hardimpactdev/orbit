//! Project lookup for server workflows, and the project of an Orbit Instance's checkout.
use std::path::Path;

use conn_engine::ProjectConfig;
use serde_json::Value;

/// Where Orbit puts an Instance's checkout: in a Mac VM guest, and in a container. The Orbit
/// Agent names the project by these exact paths. A Mac guest has both, because its `/srv` is a
/// link to `/Users/Shared/srv`: the real folder comes first, and a container has only the other.
pub(crate) const INSTANCE_WORKSPACES: [&str; 2] = ["/Users/Shared/srv/workspace", "/srv/workspace"];

/// The checkout of the Orbit Instance this server runs in, the first of `folders` that exists, as
/// a project the engine adds when it opens; the engine leaves a folder alone that a row already has, a deleted one too. `None`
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
    use std::sync::Arc;

    use conn_engine::{Engine, EngineConfig, EngineError, SqliteEngine, fake::FakeProvider};
    use serde_json::json;

    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn an_orbit_instance_registers_its_checkout_once() {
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

    /// [`INSTANCE_WORKSPACES`] below the folder `root`, which stands for `/`.
    fn workspaces_in(root: &str) -> [String; 2] {
        INSTANCE_WORKSPACES.map(|folder| format!("{root}{folder}"))
    }

    /// The root [`instance_workspace`] picks below `root`, as the Instance itself sees it.
    fn picked(root: &str) -> String {
        let folders = workspaces_in(root);
        let folders: Vec<&str> = folders.iter().map(String::as_str).collect();
        let instance = json!({"orbitInstance": {"projectSlug": "acme"}});
        let project = instance_workspace(&instance, &folders).expect("a checkout");
        project
            .workspace_root
            .strip_prefix(root)
            .unwrap()
            .to_owned()
    }

    #[test]
    fn a_container_registers_srv_workspace() {
        let dir = std::env::temp_dir().join(format!("conn-container-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(dir.join("srv/workspace")).unwrap();

        let root = picked(dir.to_str().unwrap());
        assert_eq!(root, "/srv/workspace");
        assert_eq!(
            SqliteEngine::project_id_for(&root),
            "project:697001a97dde0d09"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// In a Mac guest `/srv` links to `/Users/Shared/srv`, so both checkout paths exist. The Orbit
    /// Agent launches task threads in the real folder, under that folder's project id.
    #[tokio::test(flavor = "current_thread")]
    async fn a_mac_guest_registers_the_real_folder_and_launches_task_threads_there() {
        let dir = std::env::temp_dir().join(format!("conn-mac-guest-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(dir.join("Users/Shared/srv/workspace")).unwrap();
        let dir = dir.canonicalize().unwrap();
        std::os::unix::fs::symlink(dir.join("Users/Shared/srv"), dir.join("srv")).unwrap();
        let base = dir.to_str().unwrap();
        let folders = workspaces_in(base);
        assert!(folders.iter().all(|folder| Path::new(folder).is_dir()));

        let root = picked(base);
        assert_eq!(root, "/Users/Shared/srv/workspace");
        assert_eq!(
            SqliteEngine::project_id_for(&root),
            "project:50f7c518676ca542"
        );

        let checkout = format!("{base}{root}");
        let project = SqliteEngine::project_id_for(&checkout);
        let launch = |id: &str| {
            json!({
                "commandId": id, "threadId": id, "projectId": project, "title": "Task",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-sonnet-5"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "existing_folder", "folderPath": checkout},
            })
        };
        // The second engine is a restart: it adds no second project, replays the first launch and
        // takes a new one.
        for ids in [&["task-1"][..], &["task-1", "task-2"]] {
            let mut config = EngineConfig::new(dir.join("engine.sqlite"));
            config.home = Some(dir.join("home"));
            config.providers = vec![Arc::new(FakeProvider::new("claudeAgent"))];
            config.projects = instance_workspace(
                &json!({"orbitInstance": {"projectSlug": "acme"}}),
                &folders.each_ref().map(String::as_str),
            )
            .into_iter()
            .collect();
            let engine = SqliteEngine::open(config).unwrap();
            for id in ids {
                let launched = match engine.launch_thread(launch(id)).await {
                    Ok(launched) => launched,
                    Err(EngineError::Rejected(error)) => panic!("{id} was refused: {error}"),
                    Err(EngineError::Internal(error)) => panic!("{id} failed: {error}"),
                };
                let thread = &launched["projection"]["thread"];
                assert_eq!(thread["id"], *id);
                assert_eq!(thread["projectId"], project.as_str());
            }
            let projects = engine.projects_snapshot().await.unwrap();
            let roots: Vec<_> = projects
                .iter()
                .filter_map(|project| project["workspaceRoot"].as_str())
                .filter(|root| root.starts_with(base))
                .collect();
            assert_eq!(roots, [checkout.as_str()], "{projects:?}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
