//! `EngineConfig::linked_roots`: at open, the project registered on a link moves to the real folder.

use super::*;

const LINK: &str = "/srv/linked";
const FOLDER: &str = "/real/linked";

/// An engine on `db` that registers `roots`, with [`LINK`] as a link to [`FOLDER`] when `linked`.
fn open_at(db: &TempDb, roots: &[&str], linked: bool) -> SqliteEngine {
    let mut config = EngineConfig::new(db.path());
    config.home = Some(db.0.join("home"));
    config.providers = vec![Arc::new(FakeProvider::new("claudeAgent"))];
    config.projects = roots
        .iter()
        .map(|root| ProjectConfig {
            title: format!("Project {root}"),
            workspace_root: (*root).to_owned(),
        })
        .collect();
    if linked {
        config.linked_roots = vec![(LINK.into(), FOLDER.into())];
    }
    SqliteEngine::open(config).unwrap()
}

async fn add_thread(engine: &SqliteEngine, id: &str, root: &str) {
    let mut command = create(id, &format!("create-{id}"));
    command["projectId"] = json!(SqliteEngine::project_id_for(root));
    dispatch(engine, command).await;
}

/// The live projects as `(id, root)`.
async fn live(engine: &SqliteEngine) -> Vec<(String, String)> {
    let projects = engine.projects_snapshot().await.unwrap();
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    projects
        .iter()
        .map(|p| (text(&p["id"]), text(&p["workspaceRoot"])))
        .collect()
}

fn at(root: &str) -> (String, String) {
    (SqliteEngine::project_id_for(root), root.to_owned())
}

#[tokio::test(flavor = "current_thread")]
async fn a_linked_root_moves_its_project_with_settings_threads_and_their_links() {
    let db = TempDb::new("linked-root-moves");
    let old = SqliteEngine::project_id_for(LINK);
    let new = SqliteEngine::project_id_for(FOLDER);
    let engine = open_at(&db, &[LINK, "/other"], false);
    add_thread(&engine, "t1", LINK).await;
    add_thread(&engine, "elsewhere", "/other").await;
    let scripts = json!([{"id": "s", "name": "Test", "command": "true", "icon": "play",
                          "runOnWorktreeCreate": false}]);
    call(
        &engine,
        "projects.mutate",
        json!({"type": "project.update", "commandId": "u1", "projectId": old, "title": "Mine",
               "scripts": scripts}),
    )
    .await
    .unwrap();
    let (link, other) = (old.clone(), "someone-else");
    engine
        .inner()
        .write(move |tx| {
            let mut thread = tx.thread("t1")?.unwrap();
            thread["updatedAt"] = json!("2020-01-01T00:00:00.000Z");
            thread["linkedPullRequest"] = json!({"projectId": link, "number": 1});
            thread["pullRequests"] = json!([{"projectId": link}, {"projectId": other}]);
            thread["issues"] = json!([{"projectId": link}, {"projectId": null}]);
            tx.append(crate::store::Draft::new(
                "t1",
                "thread.metadata-updated",
                thread,
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    drop(engine);

    for _ in 0..2 {
        let engine = open_at(&db, &[FOLDER, "/other"], true);
        let mut projects = live(&engine).await;
        projects.sort();
        let mut expected = vec![at(FOLDER), at("/other")];
        expected.sort();
        assert_eq!(projects, expected);
        let projects = engine.projects_snapshot().await.unwrap();
        let moved = projects.iter().find(|p| p["id"] == new.as_str()).unwrap();
        assert_eq!(moved["title"], "Mine");
        assert_eq!(moved["scripts"], scripts);

        let thread = projection(&engine, "t1").await["thread"].clone();
        assert_eq!(thread["projectId"], new.as_str());
        assert_eq!(thread["updatedAt"], "2020-01-01T00:00:00.000Z");
        assert_eq!(thread["linkedPullRequest"]["projectId"], new.as_str());
        assert_eq!(thread["pullRequests"][0]["projectId"], new.as_str());
        assert_eq!(thread["pullRequests"][1]["projectId"], other);
        assert_eq!(thread["issues"][0]["projectId"], new.as_str());
        assert!(thread["issues"][1]["projectId"].is_null());
        let elsewhere = projection(&engine, "elsewhere").await;
        assert_eq!(elsewhere["thread"]["projectId"], at("/other").0);
    }
}

/// The folder has a live project of its own already, as when a server registered both.
#[tokio::test(flavor = "current_thread")]
async fn a_linked_root_joins_the_live_project_of_its_folder() {
    let db = TempDb::new("linked-root-joins");
    let engine = open_at(&db, &[LINK, FOLDER], false);
    add_thread(&engine, "old", LINK).await;
    add_thread(&engine, "new", FOLDER).await;
    drop(engine);

    let engine = open_at(&db, &[FOLDER], true);
    assert_eq!(live(&engine).await, [at(FOLDER)]);
    for id in ["old", "new"] {
        let thread = projection(&engine, id).await;
        assert_eq!(thread["thread"]["projectId"], at(FOLDER).0, "{id}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_project_removed_from_a_linked_root_stays_removed() {
    let db = TempDb::new("linked-root-removed");
    let engine = open_at(&db, &[LINK], false);
    call(
        &engine,
        "projects.mutate",
        json!({"type": "project.delete", "commandId": "d1", "projectId": at(LINK).0}),
    )
    .await
    .unwrap();
    drop(engine);
    for _ in 0..2 {
        let engine = open_at(&db, &[FOLDER], true);
        assert_eq!(live(&engine).await, []);
    }
}
