//! Annotations are claimed, not queued, through the method table on a real engine with the
//! fake provider: `annotations.create` and `annotations.enqueue` start no run, and
//! `annotations.claim`, `annotations.complete` and `annotations.release` are the user's own
//! actions on any claim.

use std::sync::Arc;

use conn_contract::{AnnotationCapture, from_json};
use conn_engine::{Engine, SqliteEngine};
use serde_json::{Value, json};

use super::register;
use crate::{
    laravel_app::AppHandle,
    methods::Deps,
    services::{
        annotations::{Annotations, EngineProjects},
        clock::SystemClock,
    },
    table::{CallContext, Failure, Handler, MethodTable},
};

struct Fixture {
    dir: std::path::PathBuf,
    app: AppHandle,
    engine: Arc<SqliteEngine>,
    annotations: Annotations,
    table: MethodTable,
    project: String,
}

impl Fixture {
    async fn new(name: &str) -> Self {
        Self::with_provider(name, conn_engine::fake::FakeProvider::new("claudeAgent")).await
    }

    async fn with_provider(name: &str, provider: conn_engine::fake::FakeProvider) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "conn-annotation-claim-{name}-{}",
            conn_support::uuid_v4()
        ));
        let root = dir.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.to_string_lossy().into_owned();
        let mut config = conn_engine::EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![conn_engine::ProjectConfig {
            title: "Project".into(),
            workspace_root: root.clone(),
        }];
        config.providers = vec![Arc::new(provider)];
        let engine = Arc::new(SqliteEngine::open(config).unwrap());
        let app = AppHandle::boot_with_options(&dir, None, None)
            .await
            .expect("boot app");
        let annotations = Annotations::new(
            app.clone(),
            &dir,
            Arc::new(SystemClock),
            Arc::new(EngineProjects(engine.clone())),
        );
        let mut table = MethodTable::new();
        register(
            &mut table,
            &Deps {
                features: crate::feature_ports::ServerFeatures {
                    annotations: Some(annotations.clone()),
                    ..Default::default()
                },
                engine: Some(engine.clone()),
                ..Deps::default()
            },
        );
        Self {
            dir,
            app,
            engine,
            annotations,
            table,
            project: SqliteEngine::project_id_for(&root),
        }
    }

    async fn dispatch(&self, command: Value) {
        self.engine
            .dispatch(from_json(command).unwrap())
            .await
            .unwrap_or_else(|_| panic!("command refused"));
    }

    async fn thread(&self, thread: &str) {
        self.dispatch(
            json!({"type": "thread.create", "commandId": format!("create-{thread}"),
            "threadId": thread, "projectId": self.project, "title": "Thread",
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
            "worktreePath": null, "createdBy": "user", "creationSource": "web"}),
        )
        .await;
    }

    async fn create(&self, id: &str, comment: &str) {
        let capture: AnnotationCapture = from_json(json!({"id": id, "comment": comment})).unwrap();
        self.annotations
            .create(&self.project, capture)
            .await
            .unwrap();
    }

    async fn call(&self, method: &str, input: Value) -> Result<Value, Failure> {
        let Some(Handler::Unary(handler)) = self.table.get(method) else {
            panic!("{method} is not registered");
        };
        handler(CallContext::default(), input).await
    }

    async fn record(&self, id: &str) -> Value {
        self.annotations.list(&self.project).await.unwrap()["annotations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == id)
            .unwrap_or_else(|| panic!("no annotation {id}"))
            .clone()
    }

    async fn projection(&self, thread: &str) -> Value {
        self.engine
            .get_thread_projection(thread.into())
            .await
            .unwrap()
    }

    async fn close(self) {
        drop(self.table);
        self.engine.shutdown().await;
        self.app.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The failure, checked against the contract's error union.
fn failure(result: Result<Value, Failure>) -> Value {
    match result {
        Err(Failure::Fail(error)) => {
            from_json::<conn_contract::rpc::annotations::release::Error>(error.clone())
                .unwrap_or_else(|e| panic!("{error} decodes: {e}"));
            error
        }
        other => panic!("expected a typed failure, got {other:?}"),
    }
}

/// A pin made with a thread, as older clients send it, queues nothing there: no run, no
/// message. `annotations.enqueue` is retired and queues nothing either.
#[tokio::test(flavor = "current_thread")]
async fn creating_an_annotation_queues_no_engine_run() {
    let f = Fixture::new("create").await;
    f.thread("t1").await;
    let created = f
        .call(
            "annotations.create",
            json!({"projectId": f.project, "threadId": "t1",
                "annotation": {"id": "a-1", "comment": "Tighten padding"}}),
        )
        .await
        .unwrap();
    assert_eq!(created["annotation"]["status"], "todo");
    assert!(
        created["annotation"].get("queuedThreadId").is_none(),
        "{created}"
    );
    let enqueued = f
        .call(
            "annotations.enqueue",
            json!({"projectId": f.project, "threadId": "t1", "annotationIds": ["a-1"]}),
        )
        .await
        .unwrap();
    assert_eq!(enqueued, json!({"runIds": []}));
    let projection = f.projection("t1").await;
    assert_eq!(projection["runs"], json!([]), "{projection}");
    assert_eq!(projection["messages"], json!([]), "{projection}");
    assert_eq!(f.record("a-1").await["status"], "todo");
    f.close().await;
}

/// The user's claim names its thread; complete and release act on any claim, so a stuck one
/// can be freed whoever holds it.
#[tokio::test(flavor = "current_thread")]
async fn client_claim_complete_and_force_release() {
    let f = Fixture::new("client").await;
    f.thread("worker").await;
    f.thread("other").await;
    for id in ["a", "b"] {
        f.create(id, "Fix it").await;
    }
    let claimed = f
        .call(
            "annotations.claim",
            json!({"projectId": f.project, "id": "a", "threadId": "worker"}),
        )
        .await
        .unwrap();
    assert_eq!(
        (
            claimed["annotation"]["status"].clone(),
            claimed["annotation"]["claimedByThreadId"].clone()
        ),
        (json!("in_progress"), json!("worker"))
    );
    from_json::<conn_contract::rpc::annotations::claim::Success>(claimed).unwrap();

    // A claim held by another thread: the user's release frees it.
    let released = f
        .call(
            "annotations.release",
            json!({"projectId": f.project, "id": "a", "summary": "Stuck"}),
        )
        .await
        .unwrap();
    assert_eq!(released["annotation"]["status"], "todo");
    assert_eq!(released["annotation"]["summary"], "Stuck");
    assert!(
        released["annotation"].get("claimedByThreadId").is_none(),
        "{released}"
    );
    from_json::<conn_contract::rpc::annotations::release::Success>(released).unwrap();

    // And the user's complete finishes any claim.
    f.call(
        "annotations.claim",
        json!({"projectId": f.project, "id": "b", "threadId": "other"}),
    )
    .await
    .unwrap();
    let done = f
        .call(
            "annotations.complete",
            json!({"projectId": f.project, "id": "b", "summary": "Checked"}),
        )
        .await
        .unwrap();
    assert_eq!(done["annotation"]["status"], "done");
    assert!(
        done["annotation"].get("claimedByThreadId").is_none(),
        "{done}"
    );
    from_json::<conn_contract::rpc::annotations::complete::Success>(done).unwrap();

    // A claim of one in progress, and of a missing one, fail with the contract's errors.
    f.call(
        "annotations.claim",
        json!({"projectId": f.project, "id": "a", "threadId": "worker"}),
    )
    .await
    .unwrap();
    let busy = failure(
        f.call(
            "annotations.claim",
            json!({"projectId": f.project, "id": "a", "threadId": "other"}),
        )
        .await,
    );
    assert_eq!(busy["_tag"], "AnnotationInvalidError");
    let missing = failure(
        f.call(
            "annotations.complete",
            json!({"projectId": f.project, "id": "zzz"}),
        )
        .await,
    );
    assert_eq!(
        missing,
        json!({"_tag": "AnnotationRemovedError", "id": "zzz"})
    );
    assert!(matches!(
        f.call(
            "annotations.release",
            json!({"projectId": f.project, "id": "../x"})
        )
        .await,
        Err(Failure::Die(_))
    ));
    f.close().await;
}

/// A desktop claim needs a live thread of the annotation's project as its holder.
#[tokio::test(flavor = "current_thread")]
async fn client_claim_needs_a_live_thread_of_the_project() {
    let f = Fixture::new("holder").await;
    f.thread("t1").await;
    f.create("a", "Fix it").await;
    let missing = failure(
        f.call(
            "annotations.claim",
            json!({"projectId": f.project, "id": "a", "threadId": "nope"}),
        )
        .await,
    );
    assert_eq!(
        missing,
        json!({"_tag": "AnnotationInvalidError",
            "reason": "Thread nope is not a thread of this project."})
    );
    f.dispatch(json!({"type": "thread.delete", "commandId": "delete-t1", "threadId": "t1"}))
        .await;
    let deleted = failure(
        f.call(
            "annotations.claim",
            json!({"projectId": f.project, "id": "a", "threadId": "t1"}),
        )
        .await,
    );
    assert_eq!(deleted["_tag"], "AnnotationInvalidError");
    assert!(
        matches!(
            f.call(
                "annotations.claim",
                json!({"projectId": f.project, "id": "a"})
            )
            .await,
            Err(Failure::Die(_))
        ),
        "threadId is required"
    );
    let record = f.record("a").await;
    assert_eq!(record["status"], "todo", "nothing was claimed");
    f.close().await;
}

/// Deleting the thread that holds a claim returns the annotation to `todo`.
#[tokio::test(flavor = "current_thread")]
async fn a_deleted_thread_releases_its_claims() {
    let f = Fixture::new("deleted").await;
    f.thread("t1").await;
    f.create("a", "Fix it").await;
    f.call(
        "annotations.claim",
        json!({"projectId": f.project, "id": "a", "threadId": "t1"}),
    )
    .await
    .unwrap();
    f.dispatch(json!({"type": "thread.delete", "commandId": "delete-t1", "threadId": "t1"}))
        .await;
    // The server's close hook (`Host`) calls this for each deleted thread.
    f.annotations.thread_deleted("t1").await.unwrap();
    let record = f.record("a").await;
    assert_eq!(record["status"], "todo");
    assert!(record.get("claimedByThreadId").is_none(), "{record}");
    f.close().await;
}

/// Annotations of a project this server has no row for, reached through a live thread bound
/// to its own folder (7D-8c). Unknown ids, a gone folder, an archived binding and a foreign
/// thread stay refused; tombstones, claims and screenshots work as with a row.
mod rowless {
    use super::*;
    use crate::methods::rowless_fixture_tests::{ROWLESS, Rowless};

    struct Rig {
        rowless: Rowless,
        app: AppHandle,
        annotations: Annotations,
        table: MethodTable,
        state: std::path::PathBuf,
    }

    impl Rig {
        async fn new(name: &str) -> Self {
            let rowless = Rowless::new(&format!("annotations-{name}"));
            let state = rowless.dir.join("state");
            std::fs::create_dir_all(&state).unwrap();
            let app = AppHandle::boot_with_options(&state, None, None)
                .await
                .expect("boot app");
            let annotations = Annotations::new(
                app.clone(),
                &state,
                Arc::new(SystemClock),
                Arc::new(EngineProjects(rowless.engine())),
            );
            let mut table = MethodTable::new();
            register(
                &mut table,
                &Deps {
                    features: crate::feature_ports::ServerFeatures {
                        annotations: Some(annotations.clone()),
                        ..Default::default()
                    },
                    engine: Some(rowless.engine()),
                    ..Deps::default()
                },
            );
            Self {
                rowless,
                app,
                annotations,
                table,
                state,
            }
        }

        fn folder(&self, name: &str) -> String {
            let path = self.rowless.path(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        }

        async fn call(&self, method: &str, input: Value) -> Result<Value, Failure> {
            let Some(Handler::Unary(handler)) = self.table.get(method) else {
                panic!("{method} is not registered");
            };
            handler(CallContext::default(), input).await
        }

        async fn create(&self, project: &str, id: &str) -> Result<Value, Failure> {
            self.call(
                "annotations.create",
                json!({"projectId": project, "annotation": {"id": id, "comment": "Fix it",
                    "screenshot": format!("data:image/png;base64,{}",
                        conn_support::base64::encode(b"png bytes"))}}),
            )
            .await
        }

        async fn close(self) {
            drop(self.table);
            self.rowless.engine.shutdown().await;
            self.app.shutdown().await;
        }
    }

    fn not_found(result: Result<Value, Failure>, project: &str) {
        match result {
            Err(Failure::Fail(error)) => assert_eq!(
                error,
                json!({"_tag": "AnnotationProjectNotFoundError", "projectId": project})
            ),
            other => panic!("expected the project to be unknown, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rowless_bound_folder_annotations_work_through_a_live_bound_thread() {
        let rig = Rig::new("positive").await;
        let work = rig.folder("work");
        rig.rowless.launch("t-bound", "Bound", &work, "hello").await;

        let created = rig.create(ROWLESS, "a").await.expect("create");
        assert_eq!(created["annotation"]["number"], 1, "{created}");
        assert_eq!(created["annotation"]["hasScreenshot"], true, "{created}");
        rig.create(ROWLESS, "b").await.expect("create b");

        // The screenshot stays inside the project's own folder under the annotations root.
        let shot = rig
            .annotations
            .screenshot_path(ROWLESS, "a".into())
            .await
            .unwrap()
            .expect("a screenshot");
        let root = std::fs::canonicalize(rig.state.join("annotations/project_rowless")).unwrap();
        let shot = std::fs::canonicalize(shot).unwrap();
        assert!(shot.starts_with(&root), "{}", shot.display());
        assert_eq!(std::fs::read(&shot).unwrap(), b"png bytes");
        assert!(!shot.starts_with(&work), "nothing is written in the folder");

        // The claim is held by the bound thread; complete finishes it.
        let claimed = rig
            .call(
                "annotations.claim",
                json!({"projectId": ROWLESS, "id": "a", "threadId": "t-bound"}),
            )
            .await
            .expect("claim");
        assert_eq!(claimed["annotation"]["claimedByThreadId"], "t-bound");
        let done = rig
            .call(
                "annotations.complete",
                json!({"projectId": ROWLESS, "id": "a", "summary": "Done"}),
            )
            .await
            .expect("complete");
        assert_eq!(done["annotation"]["status"], "done");

        // A removed id stays a tombstone, and numbers are not reused.
        rig.call(
            "annotations.remove",
            json!({"projectId": ROWLESS, "ids": ["b"]}),
        )
        .await
        .expect("remove");
        assert_eq!(
            failure(rig.create(ROWLESS, "b").await),
            json!({"_tag": "AnnotationRemovedError", "id": "b"})
        );
        let next = rig.create(ROWLESS, "c").await.expect("create c");
        assert_eq!(next["annotation"]["number"], 3);
        rig.rowless.assert_no_project_made().await;
        rig.close().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rowless_bound_folder_annotations_refuse_unknown_gone_archived_and_foreign() {
        let rig = Rig::new("negative").await;
        let work = rig.folder("work");
        let other = rig.folder("other");
        rig.rowless.launch("t-bound", "Bound", &work, "hello").await;
        rig.create(ROWLESS, "a").await.expect("create");

        // An id no row and no binding names.
        not_found(rig.create("project:unknown", "x").await, "project:unknown");

        // A thread bound to another project cannot hold this project's claim.
        let foreign = json!({
            "commandId": "launch-foreign", "threadId": "t-foreign",
            "projectId": "project:elsewhere", "title": "Foreign",
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "workspaceStrategy": {"type": "existing_folder", "folderPath": other},
            "initialMessage": {"messageId": "m-foreign", "text": "hello", "attachments": []},
        });
        rig.rowless.engine.launch_thread(foreign).await.unwrap();
        let refused = failure(
            rig.call(
                "annotations.claim",
                json!({"projectId": ROWLESS, "id": "a", "threadId": "t-foreign"}),
            )
            .await,
        );
        assert_eq!(refused["_tag"], "AnnotationInvalidError", "{refused}");

        // The only binding's folder is gone: the project is unknown again, data kept.
        let moved = rig.rowless.path("moved");
        std::fs::rename(&work, &moved).unwrap();
        not_found(rig.create(ROWLESS, "b").await, ROWLESS);
        not_found(
            rig.call(
                "annotations.claim",
                json!({"projectId": ROWLESS, "id": "a", "threadId": "t-bound"}),
            )
            .await,
            ROWLESS,
        );
        std::fs::rename(&moved, &work).unwrap();
        rig.create(ROWLESS, "b").await.expect("restored folder");

        // An archived thread's binding does not admit writes.
        rig.rowless.archive("t-bound").await;
        not_found(rig.create(ROWLESS, "c").await, ROWLESS);
        rig.rowless.assert_no_project_made().await;
        rig.close().await;
    }
}
