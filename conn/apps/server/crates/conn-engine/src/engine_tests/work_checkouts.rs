//! The checkouts `GET /api/orbit/work` reads ([`Engine::work_checkouts`]): every live or
//! archived thread with a stored worktree or a well-formed folder binding, deleted ones not.
//! A Conn Server that runs its task threads rowless names them by `folderPath` alone.

use super::*;

fn thread<'a>(checkouts: &'a Value, id: &str) -> Option<&'a Value> {
    checkouts["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id)
}

#[tokio::test(flavor = "current_thread")]
async fn work_checkouts_name_bound_folders_and_worktrees() {
    let db = TempDb::new("work-checkouts");
    let (engine, _) = open(&db);
    let cases = [
        (
            "bound",
            json!({"folderPath": "/srv/workspace", "worktreePath": null}),
        ),
        (
            "archived",
            json!({"folderPath": "/srv/archived", "worktreePath": null}),
        ),
        (
            "deleted",
            json!({"folderPath": "/srv/deleted", "worktreePath": null}),
        ),
        (
            "both",
            json!({"folderPath": "/srv/workspace",
                   "worktreePath": "/srv/workspace/.worktrees/foo", "branch": "foo"}),
        ),
        (
            "worktree",
            json!({"worktreePath": "/srv/wt", "branch": "wt"}),
        ),
        (
            "relative",
            json!({"folderPath": "srv/workspace", "worktreePath": null}),
        ),
        ("empty", json!({"folderPath": "", "worktreePath": null})),
        ("number", json!({"folderPath": 42, "worktreePath": null})),
        ("unbound", json!({})),
    ];
    for (id, fields) in &cases {
        let mut command = create(id, &format!("{id}:create"));
        let mut fields = fields.clone();
        // A managed worktree is made at creation, as the shell column stores it.
        let map = fields.as_object_mut().unwrap();
        if let Some(path) = map.get("worktreePath").filter(|p| p.is_string()).cloned() {
            command["worktreePath"] = path;
            command["branch"] = map.remove("branch").unwrap();
            map.remove("worktreePath");
        }
        dispatch(&engine, command).await;
        if !map.is_empty() {
            engine.seed_thread_fields(id, fields).await.unwrap();
        }
    }
    dispatch(
        &engine,
        json!({"type": "thread.archive", "commandId": "archived:archive", "threadId": "archived"}),
    )
    .await;
    dispatch(
        &engine,
        json!({"type": "thread.delete", "commandId": "deleted:delete", "threadId": "deleted"}),
    )
    .await;

    let checkouts = engine.work_checkouts().await.unwrap();
    let projects = checkouts["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 1, "{checkouts}");
    assert_eq!(projects[0]["workspaceRoot"], ROOT);

    let bound = thread(&checkouts, "bound").expect("a rowless bound thread is read");
    assert_eq!(bound["folderPath"], "/srv/workspace");
    assert_eq!(bound["worktreePath"], Value::Null);
    assert_eq!(bound["projectId"], project_id());
    let archived = thread(&checkouts, "archived").expect("an archived bound thread is read");
    assert_eq!(archived["folderPath"], "/srv/archived");
    assert!(thread(&checkouts, "deleted").is_none(), "{checkouts}");
    let both = thread(&checkouts, "both").expect("a bound worktree thread is read");
    assert_eq!(both["folderPath"], "/srv/workspace");
    assert_eq!(both["worktreePath"], "/srv/workspace/.worktrees/foo");
    let worktree = thread(&checkouts, "worktree").expect("a worktree thread is read");
    assert_eq!(worktree["worktreePath"], "/srv/wt");
    assert_eq!(worktree["folderPath"], Value::Null);
    for id in ["relative", "empty", "number", "unbound"] {
        assert!(thread(&checkouts, id).is_none(), "{id}: {checkouts}");
    }
}
