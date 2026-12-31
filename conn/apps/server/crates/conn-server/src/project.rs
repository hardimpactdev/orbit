//! Project lookup for server workflows, and the project of an Orbit Instance's checkout.
use std::path::Path;

use conn_engine::{ProjectConfig, SqliteEngine};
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

/// The other `folders` that are links to the checkout at `root`, each as `(link, root)`. An older
/// server registered a Mac guest's checkout through its link, and the engine moves that project
/// ([`conn_engine::EngineConfig::linked_roots`]). Only a folder that resolves to the very directory
/// of `root` counts, so a container has none. Reads the file system, as [`instance_workspace`].
pub(crate) fn linked_workspaces(root: &str, folders: &[&str]) -> Vec<(String, String)> {
    let Ok(real) = std::fs::canonicalize(root) else {
        return Vec::new();
    };
    folders
        .iter()
        .filter(|folder| **folder != root)
        .filter(|folder| std::fs::canonicalize(folder).is_ok_and(|path| path == real))
        .map(|folder| ((*folder).to_owned(), root.to_owned()))
        .collect()
}

/// Takes what `app.sqlite` keeps by project along with a project the engine moved: scheduled tasks
/// and saved secrets. It runs at every start, before anything reads them, so a stop between the two
/// databases is made up for. Rows of a project that still lives stay.
pub(crate) async fn move_saved_rows(
    app: &crate::laravel_app::AppHandle,
    engine: &dyn conn_engine::Engine,
    linked_roots: &[(String, String)],
) -> Result<(), String> {
    if linked_roots.is_empty() {
        return Ok(());
    }
    let projects = engine
        .projects_snapshot()
        .await
        .map_err(|_| "Could not read the projects.")?;
    let live = |id: &str| projects.iter().any(|project| project["id"] == id);
    for (link, folder) in linked_roots {
        let from = SqliteEngine::project_id_for(link);
        let to = SqliteEngine::project_id_for(folder);
        if live(&from) || !live(&to) {
            continue;
        }
        app.scope(async || {
            laravel::db::transaction(async |tx| {
                laravel::db::query!(
                    tx,
                    "UPDATE scheduled_tasks SET project_id = {to} WHERE project_id = {from}"
                )
                .update()
                .await?;
                laravel::db::query!(
                    tx,
                    "UPDATE secret_requests SET project_id = {to} WHERE project_id = {from}"
                )
                .update()
                .await?;
                Ok(())
            })
            .await
        })
        .await
        .map_err(|error: laravel::Error| format!("Could not move the project's rows: {error}"))?;
    }
    Ok(())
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

    use conn_engine::{Engine, EngineConfig, EngineError, fake::FakeProvider};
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

    /// The live projects below `base`, as `(id, title, root)`.
    async fn owners(engine: &SqliteEngine, base: &str) -> Vec<(String, String, String)> {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let projects = engine.projects_snapshot().await.unwrap();
        projects
            .iter()
            .map(|p| (text(&p["id"]), text(&p["title"]), text(&p["workspaceRoot"])))
            .filter(|(_, _, root)| root.starts_with(base))
            .collect()
    }

    async fn launched(engine: &SqliteEngine, input: Value) -> Result<Value, String> {
        match engine.launch_thread(input).await {
            Ok(launched) => Ok(launched["projection"]["thread"].clone()),
            Err(EngineError::Rejected(error)) => Err(error["message"].to_string()),
            Err(EngineError::Internal(error)) => panic!("the launch failed: {error}"),
        }
    }

    /// A Mac guest whose state an older server made: it registered the link `/srv/workspace`. The
    /// update moves that project to the real folder with its settings and threads, so the launch
    /// that was refused goes through on its retry, and nothing moves again on a later start.
    #[tokio::test(flavor = "current_thread")]
    async fn a_mac_guest_moves_the_project_an_older_server_registered_through_the_link() {
        let dir = std::env::temp_dir().join(format!("conn-mac-update-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(dir.join("Users/Shared/srv/workspace")).unwrap();
        let dir = dir.canonicalize().unwrap();
        std::os::unix::fs::symlink(dir.join("Users/Shared/srv"), dir.join("srv")).unwrap();
        let base = dir.to_str().unwrap();
        let link = format!("{base}/srv/workspace");
        let checkout = format!("{base}/Users/Shared/srv/workspace");
        let old_project = SqliteEngine::project_id_for(&link);
        let project = SqliteEngine::project_id_for(&checkout);

        let config = || {
            let mut config = EngineConfig::new(dir.join("engine.sqlite"));
            config.home = Some(dir.join("home"));
            config.providers = vec![Arc::new(FakeProvider::new("claudeAgent"))];
            config
        };
        let launch = |id: &str, project: &str, strategy: Value| {
            json!({
                "commandId": id, "threadId": id, "projectId": project, "title": "Task",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-sonnet-5"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": strategy,
            })
        };
        let task = |id: &str| {
            let folder = json!({"type": "existing_folder", "folderPath": checkout});
            launch(id, &project, folder)
        };

        // The older server.
        {
            let mut config = config();
            config.projects = vec![ProjectConfig {
                title: "Older title".into(),
                workspace_root: link.clone(),
            }];
            let engine = SqliteEngine::open(config).unwrap();
            let folder = json!({"type": "existing_folder", "folderPath": checkout});
            for (id, strategy) in [("root", json!({"type": "root"})), ("bound", folder)] {
                launched(&engine, launch(id, &old_project, strategy))
                    .await
                    .unwrap();
            }
            let refusal = launched(&engine, task("task-1")).await.unwrap_err();
            assert!(refusal.contains(&old_project), "{refusal}");
        }

        // The updated server, then a restart of it.
        for ids in [&["task-1"][..], &["task-1", "task-2"]] {
            let mut config = config();
            register(&mut config, &workspaces_in(base));
            let engine = SqliteEngine::open(config).unwrap();
            assert_eq!(
                owners(&engine, base).await,
                [(project.clone(), "Older title".to_owned(), checkout.clone())]
            );
            for id in ids {
                let thread = launched(&engine, task(id)).await.unwrap();
                assert_eq!(thread["id"], *id);
                assert_eq!(thread["projectId"], project.as_str());
            }
            for id in ["root", "bound"] {
                let kept = engine.get_thread_projection(id.into()).await.unwrap();
                assert_eq!(kept["thread"]["projectId"], project.as_str(), "{id}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Registers the checkout in `folders` as `serve` does.
    fn register(config: &mut EngineConfig, folders: &[String]) {
        let folders: Vec<&str> = folders.iter().map(String::as_str).collect();
        let instance = json!({"orbitInstance": {"projectSlug": "acme"}});
        let project = instance_workspace(&instance, &folders).expect("a checkout");
        config.linked_roots = linked_workspaces(&project.workspace_root, &folders);
        config.projects = vec![project];
    }

    #[test]
    fn only_a_link_to_the_same_folder_is_a_linked_workspace() {
        let dir = std::env::temp_dir().join(format!("conn-links-{}", conn_support::uuid_v4()));
        for folder in ["real", "separate"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
        }
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let (real, link, separate, missing) = (
            path("real"),
            path("link"),
            path("separate"),
            path("missing"),
        );
        assert_eq!(
            linked_workspaces(&real, &[&real, &link, &separate, &missing]),
            [(link, real.clone())]
        );
        // A container has only its own folder.
        assert!(linked_workspaces(&real, &[&missing, &real]).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The project of every scheduled task and saved secret, in the order they were added.
    async fn saved_projects(app: &crate::laravel_app::AppHandle) -> Vec<String> {
        app.scope(async || {
            laravel::db::query!(
                "SELECT project_id FROM scheduled_tasks UNION ALL SELECT project_id FROM secret_requests"
            )
            .select()
            .await
        })
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get::<String>("project_id").unwrap())
        .collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn scheduled_tasks_and_secrets_follow_a_moved_project() {
        let dir = std::env::temp_dir().join(format!("conn-moved-rows-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = crate::laravel_app::boot(&dir).await.unwrap();
        let old = SqliteEngine::project_id_for("/link");
        let new = SqliteEngine::project_id_for("/real");
        for (n, project) in [old.clone(), "other".to_owned()].into_iter().enumerate() {
            let id = format!("row-{n}");
            app.scope(async || {
                laravel::db::query!(
                    "INSERT INTO scheduled_tasks (task_id, title, prompt, schedule_json, project_id,
                         workspace_strategy_json, model_selection_json, runtime_mode, interaction_mode,
                         created_by, creation_source, created_at, updated_at, last_run_status)
                     VALUES ({id}, 't', 'p', '{{}}', {project}, '{{}}', '{{}}', 'full-access', 'default',
                         'user', 'web', 'now', 'now', 'never')"
                )
                .insert()
                .await?;
                laravel::db::query!(
                    "INSERT INTO secret_requests (reference, project_id, value, saved_at_ms, expires_at_ms)
                     VALUES ({id}, {project}, 'synthetic', 1, 2)"
                )
                .insert()
                .await
            })
            .await
            .unwrap();
        }
        let links = [("/link".to_owned(), "/real".to_owned())];
        let open = |root: &str, links: &[(String, String)]| {
            let mut config = EngineConfig::new(dir.join("engine.sqlite"));
            config.projects = vec![ProjectConfig {
                title: "Project".into(),
                workspace_root: root.into(),
            }];
            config.linked_roots = links.to_vec();
            SqliteEngine::open(config).unwrap()
        };

        // The old project lives: its rows stay.
        let engine = open("/link", &[]);
        move_saved_rows(&app, &engine, &links).await.unwrap();
        assert_eq!(
            saved_projects(&app).await,
            [old.as_str(), "other", old.as_str(), "other"]
        );
        drop(engine);

        for _ in 0..2 {
            let engine = open("/real", &links);
            move_saved_rows(&app, &engine, &links).await.unwrap();
            assert_eq!(
                saved_projects(&app).await,
                [new.as_str(), "other", new.as_str(), "other"]
            );
        }
        app.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}
