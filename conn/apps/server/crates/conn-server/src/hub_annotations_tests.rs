//! Orbit-managed annotations, offline: a real `/etc/orbit/instance` file read by
//! [`Environment`], a real engine with no project rows and threads bound to the checkout
//! (7D-8c), the real [`Annotations`] store, and a fake Hub behind the real
//! [`HubAnnotationClient`]. The checkout's annotations go to the Hub; a second folder stays
//! on SQLite and never calls it.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use conn_contract::{AnnotationCapture, AnnotationRemoveInputScope, from_json};
use conn_engine::{Engine, EngineConfig, SqliteEngine, fake::FakeProvider};
use conn_mcp::{AnnotationViewer, ClaimCheck};
use serde_json::{Value, json};

use super::*;
use crate::{
    laravel_app::AppHandle,
    orbit_link::{HubRequest, HubTransport},
    services::{
        annotations::{Annotations, EngineProjects, StagedAnnotation},
        clock::SystemClock,
    },
};

const ORBIT_PROJECT: i64 = 7;
const CHECKOUT_THREAD: &str = "thread-checkout";
const SECOND_THREAD: &str = "thread-second";
const OTHER_THREAD: &str = "thread-other";

/// What the fake Hub holds and saw.
#[derive(Default)]
struct HubState {
    rows: Vec<Value>,
    next_id: i64,
    keys: HashMap<String, i64>,
    seen: Vec<HubRequest>,
    /// Each annotation's stored screenshot: its type and bytes.
    screenshots: HashMap<i64, (String, Vec<u8>)>,
    /// The answer to the next request, instead of serving it.
    fail_next: Option<Option<(u16, Value)>>,
    /// The answer to a request this picks, instead of serving it: `Some(None)` unreachable.
    fail_when: Option<FailWhen>,
}

type FailWhen = Box<dyn FnMut(&HubRequest) -> Option<Option<(u16, Value)>> + Send>;

type Hub = Arc<Mutex<HubState>>;

fn refusal(status: u16, code: &str, details: Value) -> (u16, Value) {
    (
        status,
        json!({"error": {"code": code, "message": "refused", "details": details}}),
    )
}

fn query_of(path: &str) -> (String, HashMap<String, String>) {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let query = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    (path.to_owned(), query)
}

/// The fake Hub's answer to one request: the routes of `docs/openapi.json`, as far as these
/// tests need them.
fn serve(state: &mut HubState, request: &HubRequest) -> (u16, Value) {
    let (path, query) = query_of(&request.path);
    let body: Value = request
        .body
        .as_deref()
        .map(|b| serde_json::from_str(b).unwrap())
        .unwrap_or(Value::Null);
    let not_found = || refusal(404, "not_found", Value::Null);
    if path == "/api/v1/annotations" {
        if request.method == "GET" {
            let rows: Vec<Value> = state
                .rows
                .iter()
                .filter(|r| {
                    r["owner"]["environment_id"] == query["environment_id"].as_str()
                        && r["owner"]["thread_id"] == query["thread_id"].as_str()
                        && query["project_id"].parse::<i64>().ok() == r["project_id"].as_i64()
                })
                .cloned()
                .collect();
            return (
                200,
                json!({"data": rows, "meta": {"cursor": "c", "mode": "full",
                "full_refresh_required": false, "removed": []}}),
            );
        }
        let key = request.idempotency_key.clone().unwrap();
        if let Some(id) = state.keys.get(&key) {
            let row = state.rows.iter().find(|r| r["id"] == *id).unwrap().clone();
            return (200, json!({"data": row, "meta": {"replayed": true}}));
        }
        state.next_id += 1;
        let id = state.next_id;
        let project = body["target"]["expected_target"]["project_id"].clone();
        let number = state
            .rows
            .iter()
            .filter(|r| r["project_id"] == project)
            .count()
            + 1;
        let row = json!({
            "id": id, "project_id": project, "instance_id": 41, "number": number,
            "revision": 1, "status": "todo", "comment": body["capture"]["comment"],
            "summary": null, "question": false,
            "capture": {
                "environment_id": body["capture"]["environment_id"],
                "capture_id": body["capture"]["capture_id"],
                "surface": body["target"]["surface"],
                "details": body["capture"]["details"],
            },
            "created_by": "node", "owner": {"environment_id": body["environment_id"],
                "thread_id": body["thread_id"]},
            "binding": {"task_id": null, "attempt_id": null}, "claim": null,
            "screenshot": null, "completed_at": null,
            "created_at": "2026-12-20T10:00:00.000Z", "updated_at": "2026-12-20T10:00:00.000Z",
        });
        state.keys.insert(key, id);
        state.rows.push(row.clone());
        return (201, json!({"data": row}));
    }
    let rest = path.strip_prefix("/api/v1/annotations/").unwrap();
    let (raw, action) = rest.split_once('/').unwrap_or((rest, ""));
    let Ok(id) = raw.parse::<i64>() else {
        return not_found();
    };
    let owner = if request.method == "DELETE" || request.method == "PUT" {
        json!({"environment_id": query["environment_id"], "thread_id": query["thread_id"]})
    } else {
        json!({"environment_id": body["environment_id"], "thread_id": body["thread_id"]})
    };
    let Some(at) = state
        .rows
        .iter()
        .position(|r| r["id"] == id && r["owner"] == owner)
    else {
        return not_found();
    };
    if (request.method, action) == ("PUT", "screenshot") {
        let upload = request.upload.clone().unwrap();
        let stored = (upload.content_type.to_owned(), upload.bytes);
        let view = json!({"mime": stored.0, "byte_size": stored.1.len()});
        return match state.screenshots.get(&id) {
            Some(had) if *had == stored => (200, json!({"data": view, "meta": {"replayed": true}})),
            Some(_) => refusal(409, "annotation_asset.conflict", Value::Null),
            None => {
                state.screenshots.insert(id, stored);
                state.rows[at]["screenshot"] = view.clone();
                (201, json!({"data": view}))
            }
        };
    }
    if request.method == "DELETE" {
        state.rows.remove(at);
        return (200, json!({"data": {"removed": true}}));
    }
    let row = &mut state.rows[at];
    let status = row["status"].as_str().unwrap().to_owned();
    let claimant = body["claimant_thread_id"].as_str();
    match (request.method, action) {
        ("POST", "claim") => {
            if status != "todo" {
                return refusal(409, "annotation.not_claimable", json!({"status": status}));
            }
            row["status"] = json!("in_progress");
            row["claim"] = json!({"thread_id": claimant.unwrap_or(owner["thread_id"].as_str().unwrap()),
                "claimed_at": "2026-12-20T10:01:00.000Z"});
        }
        ("POST", "complete" | "release") => {
            if status != "in_progress" {
                return refusal(409, "annotation.not_claimed", json!({"status": status}));
            }
            if claimant.is_some_and(|c| row["claim"]["thread_id"] != c) {
                return refusal(409, "annotation.claimed", Value::Null);
            }
            row["claim"] = Value::Null;
            row["summary"] = body["summary"].clone();
            if action == "complete" {
                row["status"] = json!("done");
                row["completed_at"] = json!("2026-12-20T10:02:00.000Z");
            } else {
                row["status"] = json!("todo");
                row["question"] = json!(body["question"] == true);
            }
        }
        ("PATCH", "") | ("POST", "reassign") => {
            if body["expected_revision"] != row["revision"] {
                return refusal(409, "annotation.revision_conflict", Value::Null);
            }
            if action == "reassign" {
                row["owner"] = body["to"].clone();
            } else if status == "done" {
                return refusal(409, "annotation.done", Value::Null);
            } else {
                row["comment"] = body["comment"].clone();
            }
        }
        _ => return not_found(),
    }
    let revision = row["revision"].as_i64().unwrap() + 1;
    row["revision"] = json!(revision);
    (200, json!({"data": row.clone()}))
}

fn fake_hub() -> (Hub, HubTransport) {
    let hub: Hub = Arc::default();
    let state = hub.clone();
    let transport: HubTransport = Arc::new(move |request: HubRequest| {
        let mut state = state.lock().unwrap();
        state.seen.push(request.clone());
        let picked = state.fail_when.as_mut().and_then(|pick| pick(&request));
        let answer = match state.fail_next.take().or(picked) {
            Some(None) => Err("unreachable".to_owned()),
            Some(Some(answer)) => Ok(answer),
            None => Ok(serve(&mut state, &request)),
        };
        let answer = answer.map(|(status, body)| (status, body.to_string()));
        Box::pin(async move { answer })
    });
    (hub, transport)
}

fn instance_file(dir: &Path) -> PathBuf {
    let file = dir.join("instance");
    std::fs::write(
        &file,
        format!(
            "# Managed by Orbit.\nORBIT_PROJECT_ID={ORBIT_PROJECT}\nORBIT_INSTANCE_ID=41\n\
             ORBIT_PROJECT=hauzer\nORBIT_INSTANCE=t3-1\nORBIT_NODE=beast\n\
             ORBIT_URL=https://t3-1.Hauzer.test\n"
        ),
    )
    .unwrap();
    file
}

struct Rig {
    dir: PathBuf,
    app: AppHandle,
    engine: Arc<SqliteEngine>,
    environment: Arc<Environment>,
    annotations: Annotations,
    managed: Arc<HubAnnotations>,
    hub: Hub,
    /// The checkout's folder-derived project id: no project row holds it.
    checkout: String,
    /// A second folder's project id, also rowless: it stays local.
    other: String,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Rig {
    /// `served_by_link`: the server serves the checkout through a symlink, as an Instance may
    /// (`/srv/workspace` → the real folder).
    async fn new(name: &str, with_instance: bool, served_by_link: bool) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "conn-hub-annotations-{name}-{}",
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(dir.join("checkout")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let checkout_folder = dir.join("checkout");
        let other_folder = dir.join("other");
        let served = if served_by_link {
            let link = dir.join("workspace");
            std::os::unix::fs::symlink(&checkout_folder, &link).unwrap();
            link
        } else {
            checkout_folder.clone()
        };
        let checkout = SqliteEngine::project_id_for(checkout_folder.to_str().unwrap());
        let other = SqliteEngine::project_id_for(other_folder.to_str().unwrap());

        let mut config = EngineConfig::new(dir.join("engine.sqlite"));
        config.providers = vec![Arc::new(FakeProvider::new("claudeAgent"))];
        let engine = Arc::new(SqliteEngine::open(config).unwrap());
        for (thread, project, folder) in [
            (CHECKOUT_THREAD, &checkout, &checkout_folder),
            (SECOND_THREAD, &checkout, &checkout_folder),
            (OTHER_THREAD, &other, &other_folder),
        ] {
            launch(&engine, thread, project, folder.to_str().unwrap()).await;
        }

        let state = dir.join("state");
        let mut environment =
            Environment::load(&state, None, served.clone(), Default::default()).unwrap();
        let instance = if with_instance {
            instance_file(&dir)
        } else {
            dir.join("no-instance")
        };
        environment.set_orbit_instance_file(instance);
        let environment = Arc::new(environment);

        let app = AppHandle::boot_with_options(&state, None, None)
            .await
            .expect("boot app");
        let dyn_engine: Arc<dyn Engine> = engine.clone();
        let projects = EngineProjects::new(dyn_engine.clone()).serving(served);
        let annotations = Annotations::new(
            app.clone(),
            &state,
            Arc::new(SystemClock),
            Arc::new(projects.clone()),
        );
        let (hub, transport) = fake_hub();
        let managed = Arc::new(HubAnnotations::new(
            Ok(HubAnnotationClient::new(transport)),
            &environment,
            Arc::new(projects),
            dyn_engine,
        ));
        annotations.manage_with(managed.clone()).unwrap();
        Self {
            dir,
            app,
            engine,
            environment,
            annotations,
            managed,
            hub,
            checkout,
            other,
        }
    }

    fn seen(&self) -> Vec<HubRequest> {
        self.hub.lock().unwrap().seen.clone()
    }

    fn fail_next(&self, answer: Option<(u16, Value)>) {
        self.hub.lock().unwrap().fail_next = Some(answer);
    }

    fn scope(&self) -> ManagedScope {
        ManagedScope {
            project_id: self.checkout.clone(),
            orbit_project_id: ORBIT_PROJECT,
        }
    }

    async fn create(
        &self,
        project: &str,
        capture: Value,
        thread: Option<&str>,
    ) -> Result<Value, AnnotationError> {
        let capture: AnnotationCapture = from_json(capture).unwrap();
        let owner = crate::services::annotations::AnnotationOwner {
            thread_id: thread.map(str::to_owned),
            draft_id: None,
        };
        self.annotations.create_owned(project, capture, owner).await
    }

    async fn list(&self, project: &str) -> Vec<Value> {
        let list = self.annotations.list(project).await.unwrap();
        list["annotations"].as_array().unwrap().clone()
    }

    async fn shutdown(self) {
        self.app.clone().shutdown().await;
    }
}

async fn launch(engine: &SqliteEngine, id: &str, project: &str, folder: &str) {
    let input = json!({
        "commandId": format!("launch-{id}"), "threadId": id, "projectId": project,
        "title": id,
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "workspaceStrategy": {"type": "existing_folder", "folderPath": folder},
        "initialMessage": {"messageId": format!("m-{id}"), "text": "hello", "attachments": []},
    });
    if let Err(error) = engine.launch_thread(input).await {
        panic!("the launch of {id} was refused: {error:?}");
    }
}

fn page(comment: &str) -> Value {
    json!({"id": "cap-1", "comment": comment, "url": "https://App.Example.com/settings?tab=1",
        "element": "button.save"})
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_scope_routes_the_rowless_checkout_to_the_hub_and_keeps_other_folders_local() {
    let rig = Rig::new("scope", true, true).await;
    // The engine has no project rows: the checkout and the other folder are rowless.
    let shell = rig.engine.shell_snapshot().await.unwrap();
    assert_eq!(shell["projects"], json!([]), "no project row exists");
    assert_eq!(
        rig.environment.descriptor()["orbitInstance"]["projectId"],
        ORBIT_PROJECT,
        "Environment read the real instance file"
    );

    assert_eq!(
        rig.managed.scope(rig.checkout.clone()).await.unwrap(),
        Some(rig.scope()),
        "the checkout, served through a link, is managed"
    );
    assert_eq!(
        rig.managed.scope(rig.other.clone()).await.unwrap(),
        None,
        "a second folder is not managed"
    );
    assert_eq!(
        rig.managed.scope("project:unknown".into()).await.unwrap(),
        None,
        "an unknown project is not managed"
    );

    let created = rig
        .create(
            &rig.checkout,
            page("Tighten padding"),
            Some(CHECKOUT_THREAD),
        )
        .await
        .unwrap();
    assert_eq!(created["id"], "1", "the Hub id as a decimal string");
    assert_eq!(created["projectId"], rig.checkout.as_str());
    assert_eq!(created["sourceThreadId"], CHECKOUT_THREAD);
    assert_eq!(
        created["element"], "button.save",
        "capture details come back"
    );
    let seen = rig.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (seen[0].method, seen[0].path.as_str()),
        ("POST", "/api/v1/annotations")
    );
    let body: Value = serde_json::from_str(seen[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["environment_id"], rig.environment.environment_id());
    assert_eq!(
        body["capture"]["environment_id"],
        rig.environment.environment_id()
    );
    assert_eq!(body["thread_id"], CHECKOUT_THREAD);
    assert_eq!(
        body["target"],
        json!({"surface": "commander_browser", "origin": "https://app.example.com",
            "expected_target": {"project_id": ORBIT_PROJECT}})
    );

    // The other folder stays on SQLite and never calls the Hub.
    let local = rig
        .create(&rig.other, page("Local note"), Some(OTHER_THREAD))
        .await
        .unwrap();
    assert_eq!(local["id"], "cap-1", "a local annotation keeps its own id");
    assert_eq!(local["number"], 1);
    let listed = rig.list(&rig.other).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["comment"], "Local note");
    let claimed = rig
        .annotations
        .claim(&rig.other, Some("cap-1".into()), Some(OTHER_THREAD.into()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed["status"], "in_progress");
    assert_eq!(rig.seen().len(), 1, "the local project made no Hub call");

    // The managed list reads the Hub, not SQLite.
    let managed = rig.list(&rig.checkout).await;
    assert_eq!(managed.len(), 1);
    assert_eq!(managed[0]["comment"], "Tighten padding");
    rig.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_scope_without_the_instance_file_stays_local() {
    let rig = Rig::new("no-instance", false, false).await;
    assert_eq!(rig.managed.scope(rig.checkout.clone()).await.unwrap(), None);
    let local = rig
        .create(&rig.checkout, page("Local"), Some(CHECKOUT_THREAD))
        .await
        .unwrap();
    assert_eq!(local["id"], "cap-1");
    assert!(
        rig.seen().is_empty(),
        "a host outside Orbit never calls the Hub"
    );
    rig.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_hub_routes_claim_complete_release_patch_reassign_and_delete() {
    let rig = Rig::new("routes", true, false).await;
    let project = rig.checkout.clone();
    let mut events = rig.annotations.subscribe_events();
    for (id, comment) in [("cap-1", "First"), ("cap-2", "Second")] {
        let mut capture = page(comment);
        capture["id"] = json!(id);
        rig.create(&project, capture, Some(CHECKOUT_THREAD))
            .await
            .unwrap();
    }
    assert_eq!(
        events.try_recv().unwrap().project_id,
        project,
        "create notifies"
    );
    assert_eq!(events.try_recv().unwrap().project_id, project);

    // PATCH, fenced on the revision just read.
    let updated = rig
        .annotations
        .update(&project, "1".into(), "  First, edited ".into())
        .await
        .unwrap();
    assert_eq!(updated["comment"], "First, edited");
    let patch = rig
        .seen()
        .into_iter()
        .find(|r| r.method == "PATCH")
        .unwrap();
    assert_eq!(patch.path, "/api/v1/annotations/1");
    let body: Value = serde_json::from_str(patch.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["expected_revision"], 1);
    assert_eq!(body["thread_id"], CHECKOUT_THREAD);
    assert!(events.try_recv().is_ok(), "update notifies");

    // A thread claims the oldest waiting one it owns, as `/mcp` does.
    let claimed = rig
        .annotations
        .claim(&project, None, Some(CHECKOUT_THREAD.into()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (claimed["id"].as_str(), claimed["status"].as_str()),
        (Some("1"), Some("in_progress"))
    );
    assert_eq!(claimed["claimedByThreadId"], CHECKOUT_THREAD);
    assert!(events.try_recv().is_ok(), "claim notifies");

    // Another thread sees none of them and cannot claim them.
    let second = AnnotationViewer::Thread(SECOND_THREAD.into());
    let seen_by_second = rig.annotations.list_for(&project, &second).await.unwrap();
    assert_eq!(seen_by_second["annotations"], json!([]));
    assert!(matches!(
        rig.annotations
            .claim(&project, Some("2".into()), Some(SECOND_THREAD.into()))
            .await,
        Err(AnnotationError::NotFound { .. })
    ));

    // The thread completes its claim; completing again answers it unchanged.
    let viewer = AnnotationViewer::Thread(CHECKOUT_THREAD.into());
    let done = rig
        .annotations
        .complete_as(
            &project,
            "1".into(),
            Some("Fixed".into()),
            ClaimCheck::HeldBy(Some(CHECKOUT_THREAD.into())),
            &viewer,
        )
        .await
        .unwrap();
    assert_eq!(
        (done["status"].as_str(), done["summary"].as_str()),
        (Some("done"), Some("Fixed"))
    );
    let complete = rig
        .seen()
        .into_iter()
        .rfind(|r| r.path.ends_with("/complete"))
        .unwrap();
    let body: Value = serde_json::from_str(complete.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["claimant_thread_id"], CHECKOUT_THREAD);
    let again = rig
        .annotations
        .complete(&project, "1".into(), None, ClaimCheck::Any)
        .await
        .unwrap();
    assert_eq!(
        again["status"], "done",
        "a done annotation is answered unchanged"
    );

    // The user claims by id and releases as a question.
    rig.annotations
        .claim(&project, Some("2".into()), None)
        .await
        .unwrap()
        .unwrap();
    let released = rig
        .annotations
        .release(
            &project,
            "2".into(),
            Some("Which one?".into()),
            true,
            ClaimCheck::Any,
        )
        .await
        .unwrap();
    assert_eq!(released["status"], "todo");
    assert_eq!(released["question"], true);
    assert_eq!(released["summary"], "Which one?");

    // Reassign hands it to the second thread on this server.
    let moved = rig
        .managed
        .reassign(&rig.scope(), "2", SECOND_THREAD)
        .await
        .unwrap();
    assert_eq!(moved["sourceThreadId"], SECOND_THREAD);
    let reassign = rig
        .seen()
        .into_iter()
        .find(|r| r.path.ends_with("/reassign"))
        .unwrap();
    let body: Value = serde_json::from_str(reassign.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body["to"],
        json!({"environment_id": rig.environment.environment_id(), "thread_id": SECOND_THREAD})
    );

    // The user's list gathers every owner thread's annotations by number.
    let all = rig.list(&project).await;
    let ids: Vec<_> = all.iter().map(|a| a["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["1", "2"]);

    // `remove` with scope `done` deletes only the done one, at its owner.
    let removed = rig
        .annotations
        .remove(&project, None, Some(AnnotationRemoveInputScope::Done))
        .await
        .unwrap();
    assert_eq!(removed, ["1"]);
    let delete = rig
        .seen()
        .into_iter()
        .find(|r| r.method == "DELETE")
        .unwrap();
    assert!(
        delete
            .path
            .starts_with("/api/v1/annotations/1?environment_id=")
    );
    assert!(
        delete
            .path
            .contains(&format!("thread_id={CHECKOUT_THREAD}"))
    );
    let removed = rig
        .annotations
        .remove(&project, Some(vec!["2".into()]), None)
        .await
        .unwrap();
    assert_eq!(removed, ["2"]);
    assert!(rig.list(&project).await.is_empty());

    // Nothing reached SQLite: the other project's local list is empty.
    assert!(rig.list(&rig.other).await.is_empty());
    rig.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_ids_on_a_managed_scope_are_decimal_and_others_are_not_found() {
    let rig = Rig::new("ids", true, false).await;
    let project = rig.checkout.clone();
    for id in ["cap-1", "01x", "abc"] {
        let error = rig
            .annotations
            .complete(&project, id.into(), None, ClaimCheck::Any)
            .await
            .unwrap_err();
        assert!(
            matches!(error, AnnotationError::NotFound { .. }),
            "{id}: {error:?}"
        );
        let error = rig
            .annotations
            .update(&project, id.into(), "x".into())
            .await
            .unwrap_err();
        assert!(
            matches!(error, AnnotationError::NotFound { .. }),
            "{id}: {error:?}"
        );
    }
    assert!(rig.seen().is_empty(), "a non-numeric id makes no Hub call");
    assert_eq!(
        rig.annotations.screenshot_path(&project, "1".into()).await,
        Ok(None)
    );
    rig.shutdown().await;
}

#[test]
fn annotation_capture_id_is_a_64_hex_digest_of_project_and_id() {
    let long_id = "a".repeat(200);
    let id = hub_capture_id("project:1", &long_id);
    assert_eq!(id.len(), 64);
    assert!(
        id.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    assert_eq!(id, hub_capture_id("project:1", &long_id), "deterministic");
    assert_ne!(id, hub_capture_id("project:2", &long_id), "per project");
    let expected = conn_support::hex::hex(&conn_support::hmac::sha256(
        format!("project:1:{long_id}").as_bytes(),
    ));
    assert_eq!(id, expected);
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_intake_of_a_200_char_id_sends_its_digest_as_capture_id_and_key() {
    let rig = Rig::new("capture-id", true, false).await;
    let long_id = "b".repeat(200);
    let mut capture = page("Long id");
    capture["id"] = json!(long_id);
    rig.create(&rig.checkout, capture.clone(), Some(CHECKOUT_THREAD))
        .await
        .unwrap();
    let replay = rig
        .create(&rig.checkout, capture, Some(CHECKOUT_THREAD))
        .await
        .unwrap();
    assert_eq!(replay["id"], "1", "a repeated capture replays");
    let seen = rig.seen();
    let expected = hub_capture_id(&rig.checkout, &long_id);
    for request in &seen {
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["capture"]["capture_id"], expected.as_str());
        assert_eq!(request.idempotency_key.as_deref(), Some(expected.as_str()));
    }
    assert_eq!(rig.list(&rig.checkout).await.len(), 1);
    rig.shutdown().await;
}

fn facts(url: Option<&str>) -> OrbitFacts {
    OrbitFacts {
        project_id: ORBIT_PROJECT,
        url: url.map(str::to_owned),
    }
}

fn target_of(capture: Value, orbit: &OrbitFacts) -> Result<Value, AnnotationError> {
    let capture: AnnotationCapture = from_json(capture).unwrap();
    hub_intake("project:1", orbit, "env-1", "thread-1", &capture).map(|i| i.body["target"].clone())
}

#[test]
fn annotation_target_follows_panel_then_app_then_https_origin() {
    let orbit = facts(Some("https://t3-1.hauzer.test"));
    let expected = json!({"project_id": ORBIT_PROJECT});
    // A panel id in `metadata` wins over an app and an address.
    let panel = target_of(
        json!({"id": "a", "comment": "c", "url": "https://x.test",
            "metadata": {"panel_id": "pull-requests", "appBundleId": "com.apple.Safari"}}),
        &orbit,
    )
    .unwrap();
    assert_eq!(
        panel,
        json!({"surface": "conn_panel", "panel_id": "pull-requests", "expected_target": expected})
    );
    let app = target_of(
        json!({"id": "a", "comment": "c", "url": "https://x.test",
            "metadata": {"appBundleId": "com.Apple.Safari"}}),
        &orbit,
    )
    .unwrap();
    assert_eq!(
        app,
        json!({"surface": "native_app", "app_bundle_id": "com.apple.safari",
            "expected_target": expected})
    );
    let page = target_of(
        json!({"id": "a", "comment": "c", "url": "https://Shop.Example.com/a?b=c#d"}),
        &orbit,
    )
    .unwrap();
    assert_eq!(
        page,
        json!({"surface": "commander_browser", "origin": "https://shop.example.com",
            "expected_target": expected})
    );
    // No capture address (the Device panel): the Instance's own address.
    let device = target_of(json!({"id": "a", "comment": "c"}), &orbit).unwrap();
    assert_eq!(device["origin"], "https://t3-1.hauzer.test");
}

#[test]
fn annotation_target_that_cannot_be_mapped_fails_loudly() {
    for (capture, orbit) in [
        (json!({"id": "a", "comment": "c"}), facts(None)),
        (
            json!({"id": "a", "comment": "c", "url": "http://localhost:3000/x"}),
            facts(Some("https://t3-1.hauzer.test")),
        ),
        (
            json!({"id": "a", "comment": "c", "url": "https://127.0.0.1/x"}),
            facts(None),
        ),
        (
            json!({"id": "a", "comment": "c", "url": "https://x.test:8443/"}),
            facts(None),
        ),
        (
            json!({"id": "a", "comment": "c", "metadata": {"panelId": "Bad Panel"}}),
            facts(None),
        ),
    ] {
        let error = target_of(capture.clone(), &orbit).unwrap_err();
        assert!(
            matches!(error, AnnotationError::Invalid { .. }),
            "{capture}: {error:?}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_with_an_unmappable_target_is_refused_and_stored_nowhere() {
    let rig = Rig::new("unmappable", true, false).await;
    let error = rig
        .create(
            &rig.checkout,
            json!({"id": "a", "comment": "c", "url": "http://localhost:5173/"}),
            Some(CHECKOUT_THREAD),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, AnnotationError::Invalid { .. }),
        "{error:?}"
    );
    assert!(
        rig.seen().iter().all(|r| r.method == "GET"),
        "no intake was sent"
    );
    // A capture with no owner thread has no Hub owner: refused too, not stored locally.
    let error = rig
        .create(&rig.checkout, page("x"), None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AnnotationError::Invalid { .. }),
        "{error:?}"
    );
    assert!(rig.list(&rig.checkout).await.is_empty());
    rig.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_hub_404_and_409_map_to_station_errors() {
    let rig = Rig::new("errors", true, false).await;
    let project = rig.checkout.clone();
    let viewer = AnnotationViewer::Thread(CHECKOUT_THREAD.into());
    rig.create(&project, page("One"), Some(CHECKOUT_THREAD))
        .await
        .unwrap();

    let missing = rig
        .annotations
        .claim(&project, Some("99".into()), Some(CHECKOUT_THREAD.into()))
        .await
        .unwrap_err();
    assert_eq!(
        missing,
        AnnotationError::NotFound {
            project_id: project.clone(),
            id: "99".into()
        }
    );

    rig.annotations
        .claim(&project, Some("1".into()), Some(CHECKOUT_THREAD.into()))
        .await
        .unwrap();
    let twice = rig
        .annotations
        .claim(&project, Some("1".into()), Some(CHECKOUT_THREAD.into()))
        .await
        .unwrap_err();
    assert_eq!(
        twice,
        AnnotationError::Conflict {
            id: "1".into(),
            status: "in_progress".into(),
            expected: "todo".into()
        }
    );

    let held = rig
        .annotations
        .complete_as(
            &project,
            "1".into(),
            None,
            ClaimCheck::HeldBy(Some("someone".into())),
            &viewer,
        )
        .await
        .unwrap_err();
    assert_eq!(
        held,
        AnnotationError::NotHolder {
            id: "1".into(),
            holder: None
        }
    );

    rig.fail_next(Some(refusal(
        409,
        "annotation.revision_conflict",
        Value::Null,
    )));
    let stale = rig
        .managed
        .client()
        .unwrap()
        .update(1, rig.managed.owner(CHECKOUT_THREAD), 1, "x")
        .await
        .unwrap_err();
    assert!(matches!(
        hub_error(stale, &rig.scope(), Some("1")),
        AnnotationError::Conflict { .. }
    ));
    rig.fail_next(Some(refusal(409, "annotations.task_archived", Value::Null)));
    let archived = rig
        .annotations
        .complete_as(&project, "1".into(), None, ClaimCheck::Any, &viewer)
        .await
        .unwrap_err();
    assert!(
        matches!(archived, AnnotationError::Invalid { .. }),
        "{archived:?}"
    );
    rig.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_hub_failures_surface_and_never_fall_back_to_sqlite() {
    let rig = Rig::new("failures", true, false).await;
    let project = rig.checkout.clone();
    let mut events = rig.annotations.subscribe_events();

    rig.fail_next(Some(refusal(500, "server.error", Value::Null)));
    let error = rig
        .create(&project, page("Lost?"), Some(CHECKOUT_THREAD))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, AnnotationError::Store { reason } if reason.contains("500")),
        "{error:?}"
    );

    rig.fail_next(None);
    let error = rig
        .create(&project, page("Lost?"), Some(CHECKOUT_THREAD))
        .await
        .unwrap_err();
    assert!(matches!(error, AnnotationError::Store { .. }), "{error:?}");

    rig.fail_next(Some(refusal(403, "node_access.required", Value::Null)));
    let error = rig.annotations.list(&project).await.unwrap_err();
    assert!(matches!(error, AnnotationError::Store { .. }), "{error:?}");

    assert!(
        events.try_recv().is_err(),
        "a failed Hub call notifies nothing"
    );
    // Nothing was written to SQLite: the local table has no row for the checkout.
    let rows = rig
        .app
        .scope(async || conn_app_db::models::Annotation::query().get().await)
        .await
        .unwrap();
    assert!(rows.is_empty(), "no local row was written");

    // A Hub this server cannot reach fails managed calls loudly too.
    let unreachable = HubAnnotations::new(
        Err("the Orbit Gateway address is neither https nor this machine".into()),
        &rig.environment,
        Arc::new(EngineProjects::new(rig.engine.clone()).serving(rig.dir.join("checkout"))),
        rig.engine.clone(),
    );
    let scope = unreachable.scope(project.clone()).await.unwrap();
    assert_eq!(scope, Some(rig.scope()), "the checkout stays managed");
    let error = unreachable
        .list(rig.scope(), AnnotationViewer::User)
        .await
        .unwrap_err();
    assert!(matches!(error, AnnotationError::Store { .. }), "{error:?}");
    rig.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_drafts_of_a_managed_project_stay_local_until_their_replay() {
    let rig = Rig::new("drafts", true, false).await;
    let capture: AnnotationCapture = from_json(page("Draft note")).unwrap();
    let owner = crate::services::annotations::AnnotationOwner {
        thread_id: None,
        draft_id: Some("draft-1".into()),
    };
    let draft = rig
        .annotations
        .create_owned(&rig.checkout, capture, owner)
        .await
        .unwrap();
    assert_eq!(draft["sourceDraftId"], "draft-1");
    assert!(
        rig.seen().iter().all(|r| r.method != "POST"),
        "no intake for a draft"
    );
    let listed = rig.list(&rig.checkout).await;
    assert_eq!(
        listed.len(),
        1,
        "the user's list shows the pending draft capture"
    );
    assert_eq!(listed[0]["id"], "cap-1");
    rig.shutdown().await;
}

// 8D-1a Pt2c-ii: a managed draft's staged captures replay to the Hub on its launch.

const DRAFT: &str = "draft-1";
const LAUNCHED: &str = "thread-launched";

/// The bytes a staged screenshot of `seed` holds; the fake Hub does not sniff them.
fn shot_bytes(seed: u8) -> Vec<u8> {
    vec![0x89, b'P', b'N', b'G', seed, seed, seed]
}

impl Rig {
    /// Stages a pre-send capture of `draft` with an optional `data:image/<kind>` screenshot.
    async fn stage(&self, project: &str, draft: &str, id: &str, screenshot: Option<(&str, u8)>) {
        let mut capture = json!({"id": id, "comment": format!("Note {id}"),
            "url": "https://App.Example.com/settings", "element": "button.save"});
        if let Some((kind, seed)) = screenshot {
            capture["screenshot"] = json!(format!(
                "data:image/{kind};base64,{}",
                conn_support::base64::encode(&shot_bytes(seed))
            ));
        }
        let owner = crate::services::annotations::AnnotationOwner {
            thread_id: None,
            draft_id: Some(draft.into()),
        };
        self.annotations
            .create_owned(project, from_json(capture).unwrap(), owner)
            .await
            .unwrap();
    }

    async fn staged(&self, project: &str, draft: &str) -> Vec<StagedAnnotation> {
        self.annotations
            .staged_drafts(project, draft)
            .await
            .unwrap()
    }

    /// Turns staged capture `id`'s versioned screenshot into a legacy `{id}.{extension}`, as
    /// an older server stored it.
    async fn make_legacy(&self, project: &str, id: &str, extension: &str) -> PathBuf {
        let staged = self.staged(project, DRAFT).await;
        let versioned = staged
            .iter()
            .find(|s| s.annotation_id == id)
            .and_then(|s| s.screenshot.clone())
            .unwrap();
        // `<dir>/screenshots/<nonce>/<id>.<ext>`
        let version_dir = versioned.parent().unwrap().to_owned();
        let dir = version_dir.parent().unwrap().parent().unwrap();
        let legacy = dir.join(format!("{id}.{extension}"));
        std::fs::rename(&versioned, &legacy).unwrap();
        std::fs::remove_dir(&version_dir).unwrap();
        let id = id.to_owned();
        self.app
            .scope(async || {
                laravel::db::query!(
                    "UPDATE annotations SET screenshot_file = NULL WHERE annotation_id = {id}"
                )
                .update()
                .await
            })
            .await
            .unwrap();
        legacy
    }

    async fn local_rows(&self) -> Vec<conn_app_db::models::Annotation> {
        self.app
            .scope(async || conn_app_db::models::Annotation::query().get().await)
            .await
            .unwrap()
    }

    async fn tombstones(&self) -> i64 {
        self.app
            .scope(async || {
                laravel::db::query!("SELECT COUNT(*) AS count FROM annotation_tombstones")
                    .select()
                    .await
            })
            .await
            .unwrap()[0]
            .try_get::<i64>("count")
            .unwrap()
    }

    fn fail_when(
        &self,
        pick: impl FnMut(&HubRequest) -> Option<Option<(u16, Value)>> + Send + 'static,
    ) {
        self.hub.lock().unwrap().fail_when = Some(Box::new(pick));
    }

    fn hub_writes(&self) -> usize {
        self.seen().iter().filter(|r| r.method != "GET").count()
    }

    /// `orchestration.launchThread` of `thread` in `project`'s `folder` from draft `draft`,
    /// through the real method table.
    async fn launch_from_draft(
        &self,
        thread: &str,
        project: &str,
        folder: &str,
        draft: &str,
    ) -> Result<Value, crate::table::Failure> {
        let deps = crate::methods::Deps {
            engine: Some(self.engine.clone()),
            features: crate::feature_ports::ServerFeatures {
                annotations: Some(self.annotations.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut table = crate::table::MethodTable::new();
        crate::methods::register_all(&mut table, &deps);
        let Some(crate::table::Handler::Unary(launch)) = table.get("orchestration.launchThread")
        else {
            panic!("launchThread is registered")
        };
        let input = json!({
            "commandId": format!("launch-{thread}"), "threadId": thread, "projectId": project,
            "title": thread, "sourceDraftId": draft,
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "workspaceStrategy": {"type": "existing_folder", "folderPath": folder},
        });
        launch(crate::table::CallContext::default(), input).await
    }

    fn checkout_folder(&self) -> String {
        self.dir.join("checkout").to_str().unwrap().to_owned()
    }
}

fn defect(failure: &crate::table::Failure) -> String {
    match failure {
        crate::table::Failure::Die(defect) | crate::table::Failure::Fail(defect) => {
            defect.to_string()
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_draft_replay_on_launch_sends_each_pin_and_its_screenshot_then_drops_it() {
    let rig = Rig::new("replay", true, false).await;
    let project = rig.checkout.clone();
    let long_id = format!("p{}", "a".repeat(199));
    assert_eq!(long_id.len(), 200);
    rig.stage(&project, DRAFT, &long_id, Some(("png", 1))).await;
    rig.stage(&project, DRAFT, "pin-jpg", Some(("jpeg", 2)))
        .await;
    rig.stage(&project, DRAFT, "pin-webp", Some(("webp", 3)))
        .await;
    rig.stage(&project, DRAFT, "pin-legacy-jpeg", Some(("png", 4)))
        .await;
    rig.stage(&project, DRAFT, "pin-legacy-png", Some(("png", 5)))
        .await;
    rig.stage(&project, DRAFT, "pin-plain", None).await;
    rig.stage(&project, "draft-2", "pin-other-draft", Some(("png", 6)))
        .await;
    let legacy_jpeg = rig.make_legacy(&project, "pin-legacy-jpeg", "jpeg").await;
    let legacy_png = rig.make_legacy(&project, "pin-legacy-png", "png").await;

    let staged = rig.staged(&project, DRAFT).await;
    let ids: Vec<&str> = staged.iter().map(|s| s.annotation_id.as_str()).collect();
    assert_eq!(
        ids,
        [
            long_id.as_str(),
            "pin-jpg",
            "pin-webp",
            "pin-legacy-jpeg",
            "pin-legacy-png",
            "pin-plain"
        ],
        "staged by number"
    );
    let files: Vec<PathBuf> = staged.iter().filter_map(|s| s.screenshot.clone()).collect();
    assert_eq!(files.len(), 5);
    assert!(
        files[0].to_str().unwrap().contains("/screenshots/"),
        "versioned"
    );
    assert_eq!(files[3], legacy_jpeg);
    assert_eq!(files[4], legacy_png);
    let other_file = rig.staged(&project, "draft-2").await[0]
        .screenshot
        .clone()
        .unwrap();
    assert!(rig.seen().is_empty(), "staging calls no Hub");

    let mut events = rig.annotations.subscribe_events();
    rig.launch_from_draft(LAUNCHED, &project, &rig.checkout_folder(), DRAFT)
        .await
        .unwrap();

    // Each pin: its intake, then its screenshot, in order.
    let seen = rig.seen();
    let calls: Vec<(&str, String)> = seen
        .iter()
        .map(|r| (r.method, r.path.split('?').next().unwrap().to_owned()))
        .collect();
    let post = ("POST", "/api/v1/annotations".to_owned());
    let put = |n: i64| ("PUT", format!("/api/v1/annotations/{n}/screenshot"));
    assert_eq!(
        calls,
        vec![
            post.clone(),
            put(1),
            post.clone(),
            put(2),
            post.clone(),
            put(3),
            post.clone(),
            put(4),
            post.clone(),
            put(5),
            post
        ]
    );
    let environment_id = rig.environment.environment_id().to_owned();
    for (request, id) in seen.iter().filter(|r| r.method == "POST").zip(&ids) {
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let capture_id = hub_capture_id(&project, id);
        assert_eq!(capture_id.len(), 64);
        assert!(capture_id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(body["capture"]["capture_id"], capture_id.as_str());
        assert_eq!(
            request.idempotency_key.as_deref(),
            Some(capture_id.as_str())
        );
        assert_eq!(body["environment_id"], environment_id.as_str());
        assert_eq!(body["capture"]["environment_id"], environment_id.as_str());
        assert_eq!(body["thread_id"], LAUNCHED, "owned by the launched thread");
        assert_eq!(body["capture"]["comment"], format!("Note {id}"));
        assert_eq!(
            body["target"],
            json!({"surface": "commander_browser", "origin": "https://app.example.com",
                "expected_target": {"project_id": ORBIT_PROJECT}})
        );
    }
    let uploads: Vec<(&str, Vec<u8>, String)> = seen
        .iter()
        .filter_map(|r| {
            let upload = r.upload.as_ref()?;
            Some((upload.content_type, upload.bytes.clone(), r.path.clone()))
        })
        .collect();
    let types: Vec<&str> = uploads.iter().map(|u| u.0).collect();
    assert_eq!(
        types,
        [
            "image/png",
            "image/jpeg",
            "image/webp",
            "image/jpeg",
            "image/png"
        ]
    );
    for (seed, upload) in (1..=5).zip(&uploads) {
        assert_eq!(upload.1, shot_bytes(seed));
        assert!(
            upload.2.ends_with(&format!(
                "?environment_id={}&thread_id={LAUNCHED}",
                conn_support::ids::encode_component(&environment_id)
            )),
            "{}",
            upload.2
        );
    }

    // The staged rows went without tombstones, and their screenshots with them; the other
    // draft's capture stays staged.
    let rows = rig.local_rows().await;
    let left: Vec<&str> = rows.iter().map(|r| r.annotation_id.as_str()).collect();
    assert_eq!(left, ["pin-other-draft"]);
    assert_eq!(
        rig.tombstones().await,
        0,
        "a replayed capture leaves no tombstone"
    );
    for file in &files {
        assert!(!file.exists(), "{} was retired", file.display());
    }
    assert!(other_file.exists(), "another draft's screenshot stays");
    assert!(events.try_recv().is_ok(), "the replay announced its change");

    // The user's list reads the six from the Hub and the other draft's staged capture.
    let listed = rig.list(&project).await;
    assert_eq!(listed.len(), 7);
    let replayed: Vec<&Value> = listed
        .iter()
        .filter(|a| a["sourceThreadId"] == LAUNCHED)
        .collect();
    assert_eq!(replayed.len(), 6);
    assert_eq!(
        replayed
            .iter()
            .filter(|a| a["hasScreenshot"] == true)
            .count(),
        5
    );

    // A replayed launch finds nothing staged: no Hub write.
    let writes = rig.hub_writes();
    rig.launch_from_draft(LAUNCHED, &project, &rig.checkout_folder(), DRAFT)
        .await
        .unwrap();
    assert_eq!(rig.hub_writes(), writes, "a replayed launch writes nothing");
    assert_eq!(rig.local_rows().await.len(), 1);
    rig.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_draft_replay_that_fails_midway_keeps_the_rest_staged_and_retries_cleanly() {
    let rig = Rig::new("replay-retry", true, false).await;
    let project = rig.checkout.clone();
    let folder = rig.checkout_folder();
    rig.stage(&project, DRAFT, "pin-1", Some(("png", 1))).await;
    rig.stage(&project, DRAFT, "pin-2", Some(("png", 2))).await;
    rig.stage(&project, DRAFT, "pin-3", None).await;
    let pin_2_file = rig.staged(&project, DRAFT).await[1]
        .screenshot
        .clone()
        .unwrap();

    // The Hub cannot be reached for pin 2's intake.
    let mut posts = 0;
    rig.fail_when(move |request| {
        if request.method != "POST" {
            return None;
        }
        posts += 1;
        (posts == 2).then_some(None)
    });
    let failure = rig
        .launch_from_draft(LAUNCHED, &project, &folder, DRAFT)
        .await
        .unwrap_err();
    assert!(
        defect(&failure).contains("did not all reach Orbit"),
        "{failure:?}"
    );
    let staged: Vec<String> = rig
        .staged(&project, DRAFT)
        .await
        .into_iter()
        .map(|s| s.annotation_id)
        .collect();
    assert_eq!(staged, ["pin-2", "pin-3"], "pin 1 went; pin 2 and 3 stay");
    assert!(pin_2_file.exists());
    assert_eq!(rig.hub.lock().unwrap().rows.len(), 1);

    // The retry reaches pin 2's intake but fails its screenshot upload.
    let mut puts = 0;
    rig.fail_when(move |request| {
        if request.method != "PUT" {
            return None;
        }
        puts += 1;
        (puts == 1).then(|| Some(refusal(503, "annotation_asset.store_failed", Value::Null)))
    });
    let failure = rig
        .launch_from_draft(LAUNCHED, &project, &folder, DRAFT)
        .await
        .unwrap_err();
    assert!(defect(&failure).contains("503"), "{failure:?}");
    assert_eq!(
        rig.staged(&project, DRAFT).await.len(),
        2,
        "pin 2 stays staged"
    );
    assert!(
        pin_2_file.exists(),
        "its screenshot stays until the Hub has it"
    );
    assert_eq!(rig.hub.lock().unwrap().rows.len(), 2, "pin 2 was created");
    assert!(!rig.hub.lock().unwrap().screenshots.contains_key(&2));

    // The last retry replays pin 2's intake, uploads its screenshot and sends pin 3.
    rig.hub.lock().unwrap().fail_when = None;
    let before = rig.seen().len();
    rig.launch_from_draft(LAUNCHED, &project, &folder, DRAFT)
        .await
        .unwrap();
    let after: Vec<(&str, Option<String>)> = rig.seen()[before..]
        .iter()
        .map(|r| (r.method, r.idempotency_key.clone()))
        .collect();
    assert_eq!(
        after,
        vec![
            ("POST", Some(hub_capture_id(&project, "pin-2"))),
            ("PUT", None),
            ("POST", Some(hub_capture_id(&project, "pin-3"))),
        ]
    );
    {
        let hub = rig.hub.lock().unwrap();
        assert_eq!(hub.rows.len(), 3, "no duplicate in the Hub");
        assert_eq!(hub.screenshots.len(), 2);
        assert_eq!(hub.screenshots[&2].1, shot_bytes(2));
    }
    assert!(rig.local_rows().await.is_empty(), "nothing stays staged");
    assert!(!pin_2_file.exists());
    assert_eq!(rig.tombstones().await, 0);
    rig.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_draft_replay_refused_by_a_screenshot_conflict_or_an_unmappable_target_stays_staged()
 {
    let rig = Rig::new("replay-refused", true, false).await;
    let project = rig.checkout.clone();
    let folder = rig.checkout_folder();

    // The Hub already holds other bytes for pin 1's screenshot: a 409, never a replacement.
    rig.stage(&project, DRAFT, "pin-1", Some(("png", 1))).await;
    rig.hub
        .lock()
        .unwrap()
        .screenshots
        .insert(1, ("image/png".into(), vec![9, 9, 9]));
    let file = rig.staged(&project, DRAFT).await[0]
        .screenshot
        .clone()
        .unwrap();
    let failure = rig
        .launch_from_draft(LAUNCHED, &project, &folder, DRAFT)
        .await
        .unwrap_err();
    assert!(
        defect(&failure).contains("already has another screenshot"),
        "{failure:?}"
    );
    let rows = rig.local_rows().await;
    assert_eq!(rows.len(), 1, "the staged row stays");
    assert!(
        rows[0].source_thread_id.is_none(),
        "and is not bound locally"
    );
    assert!(file.exists(), "its screenshot stays");
    assert_eq!(
        rig.hub.lock().unwrap().screenshots[&1].1,
        vec![9, 9, 9],
        "the Hub's screenshot is not replaced"
    );

    // A capture Orbit cannot place fails before any Hub write and stays staged.
    let rig2 = Rig::new("replay-unmappable", true, false).await;
    let project = rig2.checkout.clone();
    let owner = crate::services::annotations::AnnotationOwner {
        thread_id: None,
        draft_id: Some(DRAFT.into()),
    };
    let capture =
        json!({"id": "pin-bad", "comment": "Plain http", "url": "http://insecure.example"});
    rig2.annotations
        .create_owned(&project, from_json(capture).unwrap(), owner)
        .await
        .unwrap();
    rig2.stage(&project, DRAFT, "pin-good", None).await;
    let failure = rig2
        .launch_from_draft(LAUNCHED, &project, &rig2.checkout_folder(), DRAFT)
        .await
        .unwrap_err();
    assert!(defect(&failure).contains("https"), "{failure:?}");
    assert_eq!(rig2.hub_writes(), 0, "no Hub write");
    let rows = rig2.local_rows().await;
    assert_eq!(rows.len(), 2, "both stay staged");
    assert!(rows.iter().all(|r| r.source_thread_id.is_none()));
    rig2.shutdown().await;
    rig.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn annotation_draft_of_a_local_project_binds_in_sqlite_and_never_calls_the_hub() {
    let rig = Rig::new("replay-local", true, false).await;
    let other = rig.other.clone();
    rig.stage(&other, DRAFT, "pin-1", Some(("png", 1))).await;
    rig.stage(&other, DRAFT, "pin-2", None).await;
    let folder = rig.dir.join("other").to_str().unwrap().to_owned();
    rig.launch_from_draft(LAUNCHED, &other, &folder, DRAFT)
        .await
        .unwrap();
    rig.launch_from_draft(LAUNCHED, &other, &folder, DRAFT)
        .await
        .unwrap();
    assert!(rig.seen().is_empty(), "a local project never calls the Hub");
    let rows = rig.local_rows().await;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| r.source_thread_id.as_deref() == Some(LAUNCHED)),
        "bound to the launched thread"
    );
    assert!(rig.staged(&other, DRAFT).await.is_empty());

    // A managed project's draft is never bound locally, even when asked directly.
    rig.stage(&rig.checkout, DRAFT, "pin-managed", None).await;
    let error = rig
        .annotations
        .bind_draft(&rig.checkout, DRAFT, LAUNCHED)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AnnotationError::Invalid { .. }),
        "{error:?}"
    );
    assert_eq!(rig.staged(&rig.checkout, DRAFT).await.len(), 1);
    assert!(rig.seen().is_empty());
    rig.shutdown().await;
}
