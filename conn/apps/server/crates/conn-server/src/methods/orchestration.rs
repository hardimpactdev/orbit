//! `orchestration.*` methods, backed by [`conn_engine::Engine`]. Owner: track (d), engine.

use std::sync::Arc;

use conn_contract::{Command, SubscribeShellInput, SubscribeThreadInput, ThreadId, to_json};
use conn_engine::{Engine, EngineError, Subscription};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::sync::mpsc;

use super::Deps;
use crate::{
    services::annotations::{
        AnnotationError, Annotations, ManagedAnnotations, ManagedScope, validate_owner_id,
    },
    table::{Failure, ItemStream, MethodTable},
};

fn failure<E: Serialize>(error: EngineError<E>) -> Failure {
    match error {
        EngineError::Rejected(error) => Failure::fail(&error),
        EngineError::Internal(message) => Failure::die(message),
    }
}

/// Re-encodes a typed engine subscription as the table's JSON item stream.
pub(crate) fn forward<T: Serialize + Send + 'static, E: Serialize + Send + 'static>(
    mut items: Subscription<T, E>,
) -> ItemStream {
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        loop {
            let item = tokio::select! {
                _ = tx.closed() => return,
                item = items.recv() => item,
            };
            let Some(item) = item else { return };
            let ended = item.is_err();
            let item = item
                .map(|value| to_json(&value))
                .map_err(|e| Failure::fail(&e));
            if tx.send(item).await.is_err() || ended {
                return;
            }
        }
    });
    rx
}

/// Registers a unary method the engine serves through [`Engine::call`]. The payload decodes
/// into the contract's `P` first; the engine's answer must decode into `S` (or its error into
/// `E`), else the client gets a defect instead of a value it cannot read.
pub(super) fn engine_unary<P, S, E>(
    table: &mut MethodTable,
    engine: &Arc<dyn Engine>,
    tag: &'static str,
) where
    P: DeserializeOwned + Serialize + Send + 'static,
    S: DeserializeOwned + Serialize + 'static,
    E: DeserializeOwned + Serialize + 'static,
{
    let engine = engine.clone();
    table.unary(tag, move |_, input: P| {
        let engine = engine.clone();
        async move {
            match engine.call(tag, to_json(&input)).await {
                Ok(value) => conn_contract::from_json::<S>(value)
                    .map_err(|e| Failure::die(format!("{tag} built an invalid result: {e}"))),
                Err(EngineError::Rejected(error)) => match conn_contract::from_json::<E>(error) {
                    Ok(error) => Err(Failure::fail(&error)),
                    Err(e) => Err(Failure::die(format!("{tag} built an invalid error: {e}"))),
                },
                Err(EngineError::Internal(message)) => Err(Failure::die(message)),
            }
        }
    });
}

/// Registers a stream method the engine serves through [`Engine::open_stream`]; items decode
/// into `T` and a failure into `E`, as [`engine_unary`] does.
pub(super) fn engine_stream<P, T, E>(
    table: &mut MethodTable,
    engine: &Arc<dyn Engine>,
    tag: &'static str,
) where
    P: DeserializeOwned + Serialize + Send + 'static,
    T: DeserializeOwned + Serialize + Send + 'static,
    E: DeserializeOwned + Serialize + Send + 'static,
{
    let engine = engine.clone();
    table.stream(tag, move |_, input: P| {
        let engine = engine.clone();
        async move {
            let mut items = match engine.open_stream(tag, to_json(&input)).await {
                Ok(items) => items,
                Err(EngineError::Rejected(error)) => {
                    return Err(match conn_contract::from_json::<E>(error) {
                        Ok(error) => Failure::fail(&error),
                        Err(e) => Failure::die(format!("{tag} built an invalid error: {e}")),
                    });
                }
                Err(EngineError::Internal(message)) => return Err(Failure::die(message)),
            };
            let (tx, rx) = mpsc::channel(16);
            tokio::spawn(async move {
                loop {
                    let item = tokio::select! {
                        _ = tx.closed() => return,
                        item = items.recv() => item,
                    };
                    let Some(item) = item else { return };
                    let out = match item {
                        Ok(value) => conn_contract::from_json::<T>(value)
                            .map(|v| to_json(&v))
                            .map_err(|e| Failure::die(format!("{tag} built an invalid item: {e}"))),
                        Err(error) => Err(match conn_contract::from_json::<E>(error) {
                            Ok(error) => Failure::fail(&error),
                            Err(e) => Failure::die(format!("{tag} built an invalid error: {e}")),
                        }),
                    };
                    let ended = out.is_err();
                    if tx.send(out).await.is_err() || ended {
                        return;
                    }
                }
            });
            Ok(rx)
        }
    });
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadIdInput {
    thread_id: ThreadId,
}

/// Registers one engine-served method with its contract types: `unary!(table, engine, name)`
/// for `orchestration.<camelName>` with module `rpc::orchestration::<name>`.
macro_rules! unary {
    ($table:expr, $engine:expr, $module:ident, $tag:literal) => {{
        use conn_contract::rpc::orchestration::$module as m;
        engine_unary::<m::Payload, m::Success, m::Error>($table, $engine, $tag);
    }};
}
macro_rules! stream {
    ($table:expr, $engine:expr, $module:ident, $tag:literal) => {{
        use conn_contract::rpc::orchestration::$module as m;
        engine_stream::<m::Payload, m::Item, m::Error>($table, $engine, $tag);
    }};
}

/// `orchestration.startVoiceCall` and `stopVoiceCall` (`docs/voice-calls.md`). The stream is
/// the call, and the connection it came on owns it: no other connection stops it, and it ends
/// with that connection. The signaling is in the request and the `answer` item only.
fn register_voice(table: &mut MethodTable, engine: &Arc<dyn Engine>) {
    use conn_contract::rpc::orchestration::{start_voice_call as start, stop_voice_call as stop};
    fn refused(error: EngineError<Value>) -> Failure {
        match error {
            EngineError::Rejected(error) => match conn_contract::from_json::<start::Error>(error) {
                Ok(error) => Failure::fail(&error),
                Err(_) => Failure::die("a voice call built an invalid error"),
            },
            EngineError::Internal(message) => Failure::die(message),
        }
    }
    let e = engine.clone();
    table.on_disconnect(move |connection| e.end_voice_calls(connection));
    let e = engine.clone();
    table.stream(
        "orchestration.startVoiceCall",
        move |ctx, input: start::Payload| {
            let e = e.clone();
            async move {
                let mut items = e
                    .start_voice_call(ctx.connection_id, input.thread_id, input.offer_sdp)
                    .await
                    .map_err(refused)?;
                let (tx, rx) = mpsc::channel(4);
                tokio::spawn(async move {
                    loop {
                        let item = tokio::select! {
                            // Dropping `items` hangs up.
                            () = tx.closed() => return,
                            item = items.recv() => item,
                        };
                        let Some(Ok(item)) = item else { return };
                        let item = conn_contract::from_json::<start::Item>(item)
                            .map(|item| to_json(&item))
                            .map_err(|_| Failure::die("a voice call built an invalid item"));
                        if tx.send(item).await.is_err() {
                            return;
                        }
                    }
                });
                Ok(rx)
            }
        },
    );
    let e = engine.clone();
    table.unary(
        "orchestration.stopVoiceCall",
        move |ctx, input: stop::Payload| {
            let stopped = e
                .stop_voice_call(ctx.connection_id, &input.thread_id, &input.call_id)
                .map_err(refused);
            async move { stopped }
        },
    );
}

pub(super) fn register(table: &mut MethodTable, deps: &Deps) {
    let Some(engine) = deps.engine.clone() else {
        return;
    };
    register_voice(table, &engine);
    unary!(
        table,
        &engine,
        get_archived_shell_snapshot,
        "orchestration.getArchivedShellSnapshot"
    );
    unary!(
        table,
        &engine,
        get_older_settled_threads,
        "orchestration.getOlderSettledThreads"
    );
    unary!(
        table,
        &engine,
        get_thread_titles,
        "orchestration.getThreadTitles"
    );
    unary!(
        table,
        &engine,
        get_thread_link_metadata,
        "orchestration.getThreadLinkMetadata"
    );
    unary!(
        table,
        &engine,
        get_thread_family,
        "orchestration.getThreadFamily"
    );
    unary!(table, &engine, stop_workflow, "orchestration.stopWorkflow");
    table.unary(
        "orchestration.getWorkflowScript",
        |_, input: conn_contract::rpc::orchestration::get_workflow_script::Payload| async move {
            crate::workflow_script::get(input.script_path)
                .await
                .map_err(|error| Failure::fail(&error))
        },
    );
    unary!(table, &engine, get_turn_item, "orchestration.getTurnItem");
    unary!(table, &engine, get_turn_diff, "orchestration.getTurnDiff");
    unary!(
        table,
        &engine,
        get_full_thread_diff,
        "orchestration.getFullThreadDiff"
    );
    unary!(
        table,
        &engine,
        get_worktree_thread_ids,
        "orchestration.getWorktreeThreadIds"
    );
    unary!(
        table,
        &engine,
        get_native_child_work,
        "orchestration.getNativeChildWork"
    );
    unary!(table, &engine, search_thread, "orchestration.searchThread");
    unary!(
        table,
        &engine,
        search_threads,
        "orchestration.searchThreads"
    );
    unary!(
        table,
        &engine,
        force_stop_thread,
        "orchestration.forceStopThread"
    );
    stream!(
        table,
        &engine,
        search_thread_stream,
        "orchestration.searchThreadStream"
    );
    stream!(
        table,
        &engine,
        subscribe_command_output,
        "orchestration.subscribeCommandOutput"
    );
    stream!(
        table,
        &engine,
        subscribe_prompt_suggestion,
        "orchestration.subscribePromptSuggestion"
    );
    let with = |engine: &Arc<dyn Engine>| engine.clone();

    let e = with(&engine);
    table.unary(
        "orchestration.dispatchCommand",
        move |_, mut command: Command| {
            with_creation_provenance(&mut command);
            let e = e.clone();
            async move { e.dispatch(command).await.map_err(failure) }
        },
    );
    let e = with(&engine);
    table.stream(
        "orchestration.subscribeShell",
        move |_, input: SubscribeShellInput| {
            let e = e.clone();
            async move { e.subscribe_shell(input).await.map(forward).map_err(failure) }
        },
    );
    let e = with(&engine);
    table.stream(
        "orchestration.subscribeThread",
        move |_, input: SubscribeThreadInput| {
            let e = e.clone();
            async move {
                e.subscribe_thread(input)
                    .await
                    .map(forward)
                    .map_err(failure)
            }
        },
    );
    let e = with(&engine);
    let annotations = deps.features.annotations.clone();
    table.unary("orchestration.launchThread", move |_, mut input: Value| {
        let e = e.clone();
        let annotations = annotations.clone();
        // Only the server stamps a link's origin or a parent, as for `thread.create`.
        // `sourceDraftId` is the server's own, not the engine's.
        let draft_id = input.as_object_mut().and_then(|map| {
            map.remove("linkOrigin");
            map.remove("delegatedFrom");
            map.remove("sourceDraftId")
        });
        async move {
            let draft_id = match draft_id {
                None | Some(Value::Null) => None,
                Some(Value::String(draft_id)) => Some(draft_id),
                Some(_) => return Err(Failure::die("Expected a string at [\"sourceDraftId\"]")),
            };
            if let Some(draft_id) = &draft_id {
                validate_owner_id("sourceDraftId", draft_id)
                    .map_err(|error| Failure::die(error.to_string()))?;
            }
            let project_id = input["projectId"].as_str().map(str::to_owned);
            let launched = e.launch_thread(input).await.map_err(failure)?;
            if let (Some(store), Some(draft_id)) = (annotations, draft_id) {
                bind_draft_annotations(&store, &launched, project_id, &draft_id).await?;
            }
            Ok(launched)
        }
    });
    let e = with(&engine);
    table.unary(
        "orchestration.getThreadProjection",
        move |_, input: ThreadIdInput| {
            let e = e.clone();
            async move {
                e.get_thread_projection(input.thread_id)
                    .await
                    .map_err(failure)
            }
        },
    );
}

/// The launched draft's annotations get the launched thread as their owner. A failed bind
/// fails the call: the thread exists, and the client's retry replays the launch, which
/// returns the same thread, and binds again.
///
/// - A local project binds in SQLite ([`Annotations::bind_draft`]): only the rows with no
///   owner thread yet, so a replayed launch binds nothing new and never replaces an owner. It
///   never calls the Hub.
/// - An Orbit-managed project's staged captures go to the Hub instead ([`replay_drafts`]),
///   each removed from SQLite only after the Hub confirmed it. Nothing binds locally.
async fn bind_draft_annotations(
    store: &Annotations,
    launched: &Value,
    project_id: Option<String>,
    draft_id: &str,
) -> Result<(), Failure> {
    let Some(thread_id) = launched["threadId"].as_str() else {
        return Ok(());
    };
    let Some(project_id) = launched["projection"]["thread"]["projectId"]
        .as_str()
        .map(str::to_owned)
        .or(project_id)
    else {
        return Ok(());
    };
    let not_bound = |error: AnnotationError| {
        Failure::die(format!(
            "Thread {thread_id} launched, but its draft's annotations were not bound: {error} Retry the launch."
        ))
    };
    match store.managing_store(&project_id).await.map_err(not_bound)? {
        None => store
            .bind_draft(&project_id, draft_id, thread_id)
            .await
            .map(|_| ())
            .map_err(not_bound),
        Some((hub, scope)) => {
            replay_drafts(store, hub.as_ref(), scope, draft_id, thread_id)
                .await
                .map(|_| ())
                .map_err(|error| {
                    Failure::die(format!(
                        "Thread {thread_id} launched, but its draft's annotations did not all reach Orbit: {error} They stay on this server; retry the launch."
                    ))
                })
        }
    }
}

/// Replays the draft's staged captures to the managing store (the Orbit Hub), in order, owned
/// by the launched thread: each is created there, with its screenshot's bytes, and only then
/// removed from SQLite without a tombstone. The first failure stops the replay and keeps that
/// capture and the later ones staged; a retry replays them, and the Hub answers a repeated
/// capture or screenshot with the stored one. Returns how many staged rows it removed.
async fn replay_drafts(
    store: &Annotations,
    hub: &dyn ManagedAnnotations,
    scope: ManagedScope,
    draft_id: &str,
    thread_id: &str,
) -> Result<usize, AnnotationError> {
    validate_owner_id("threadId", thread_id)?;
    let project_id = scope.project_id.clone();
    let staged = store.staged_drafts(&project_id, draft_id).await?;
    let mut removed = 0;
    for capture in staged {
        let id = capture.annotation_id.clone();
        hub.replay(scope.clone(), capture, thread_id.to_owned())
            .await?;
        if store.remove_replayed(&project_id, draft_id, &id).await? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Upstream's `withCreationProvenance` (`ws.ts`): a client's command is the user's. Only the server
/// stamps a link's origin, folds in a first message, or names an agent that sent a message,
/// so a client cannot. The engine then refuses a user's notice or delegated result.
fn with_creation_provenance(command: &mut Command) {
    use conn_contract::OrchestrationV2Actor::User;
    match command {
        Command::ThreadCreate(create) => {
            create.link_origin = None;
            create.delegated_from = None;
            create.initial_message = None;
            create.created_by = User;
        }
        Command::MessageDispatch(dispatch) => {
            dispatch.created_by = User;
            dispatch.sender_thread_id = None;
            dispatch.linked_sender = None;
        }
        Command::ThreadFork(fork) => fork.created_by = User,
        Command::ThreadMergeBack(merge) => merge.created_by = User,
        Command::DelegatedTaskRequest(request) => request.created_by = User,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{CallContext, Handler};
    use conn_engine::{EngineConfig, ProjectConfig, SqliteEngine};
    use serde_json::json;

    /// Upstream's `withCreationProvenance`: only the server folds a first message into a create, so a
    /// client's `initialMessage` is dropped and cannot skip admission; a client's message is
    /// the user's.
    #[tokio::test(flavor = "current_thread")]
    async fn a_client_command_carries_only_the_users_provenance() {
        let dir =
            std::env::temp_dir().join(format!("conn-server-orch-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![ProjectConfig {
            title: "P".into(),
            workspace_root: "/tmp/p".into(),
        }];
        let fake = Arc::new(conn_engine::fake::FakeProvider::new("claudeAgent"));
        let provider: Arc<dyn conn_provider::Provider> = fake.clone();
        config.provider_set = Some(conn_provider::ProviderSet::from(vec![provider]));
        let engine: Arc<dyn Engine> = Arc::new(SqliteEngine::open(config).unwrap());
        let mut table = MethodTable::new();
        register(
            &mut table,
            &Deps {
                engine: Some(engine.clone()),
                ..Deps::default()
            },
        );
        let Some(Handler::Unary(dispatch)) = table.get("orchestration.dispatchCommand") else {
            panic!()
        };
        let create = json!({
            "type": "thread.create", "commandId": "c1", "threadId": "t1",
            "projectId": SqliteEngine::project_id_for("/tmp/p"), "title": "T",
            "modelSelection": {"instanceId": "claudeAgent", "model": "m"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null, "createdBy": "user", "creationSource": "web",
            "initialMessage": {"messageId": "m1", "text": "hi", "attachments": []},
        });
        dispatch(CallContext::default(), create).await.unwrap();
        let p = to_json(&engine.get_thread_projection("t1".into()).await.unwrap());
        assert_eq!(p["messages"], json!([]), "{p}");
        assert_eq!(p["runs"], json!([]), "{p}");
        assert_eq!(fake.sessions.load(std::sync::atomic::Ordering::SeqCst), 0);

        // A client's launch names no link and no parent.
        let Some(Handler::Unary(launch)) = table.get("orchestration.launchThread") else {
            panic!()
        };
        let launched = json!({
            "commandId": "c-launch", "threadId": "t-launch",
            "projectId": SqliteEngine::project_id_for("/tmp/p"), "title": "L",
            "modelSelection": {"instanceId": "claudeAgent", "model": "m"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "workspaceStrategy": {"type": "root"},
            "linkOrigin": {"sessionId": "s-x", "label": "X", "access": "full-access"},
            "delegatedFrom": {"environmentId": "env-x", "threadId": "t1", "title": "T"},
        });
        launch(CallContext::default(), launched).await.unwrap();
        let p = to_json(
            &engine
                .get_thread_projection("t-launch".into())
                .await
                .unwrap(),
        );
        assert!(p["thread"]["linkOrigin"].is_null(), "{p}");
        assert!(p["thread"]["delegatedFrom"].is_null(), "{p}");

        // A client's message is the user's: it cannot name an agent sender, a linked thread, a
        // notice, or a delegated result.
        let send = |id: &str, extra: Value| {
            let mut command = json!({
                "type": "message.dispatch", "commandId": format!("c-{id}"), "threadId": "t1",
                "messageId": id, "text": id, "attachments": [],
                "dispatchMode": {"type": "queue_after_active"},
                "createdBy": "agent", "creationSource": "server",
            });
            for (key, value) in extra.as_object().unwrap() {
                command[key] = value.clone();
            }
            command
        };
        let forged = send(
            "m-forged",
            json!({"senderThreadId": "t-other", "linkedSender":
                {"environmentId": "env-x", "threadId": "t-x", "title": "Agent"}}),
        );
        dispatch(CallContext::default(), forged).await.unwrap();
        let p = to_json(&engine.get_thread_projection("t1".into()).await.unwrap());
        let message = p["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == "m-forged")
            .unwrap();
        assert_eq!(message["createdBy"], "user", "{message}");
        assert!(message.get("senderThreadId").is_none(), "{message}");
        assert!(message.get("linkedSender").is_none(), "{message}");
        for extra in [
            json!({"delegatedCompletion":
                {"parentRunId": "run:t1:1", "generation": 1, "taskIds": ["node:x"]}}),
            json!({"notification":
                {"source": {"kind": "system"}, "outcome": "updated", "summary": "s"}}),
        ] {
            let refused = dispatch(CallContext::default(), send("m-auto", extra.clone())).await;
            assert!(refused.is_err(), "{extra}");
        }
        let p = to_json(&engine.get_thread_projection("t1".into()).await.unwrap());
        assert!(
            !p["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == "m-auto")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn serves_the_engine_over_json() {
        let dir = std::env::temp_dir().join(format!("conn-server-orch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![ProjectConfig {
            title: "P".into(),
            workspace_root: "/tmp/p".into(),
        }];
        let engine: Arc<dyn Engine> = Arc::new(SqliteEngine::open(config).unwrap());
        let deps = Deps {
            engine: Some(engine),
            providers: conn_provider::ProviderSet::default(),
            ..Deps::default()
        };
        let mut table = MethodTable::new();
        register(&mut table, &deps);
        for tag in [
            "orchestration.dispatchCommand",
            "orchestration.subscribeShell",
            "orchestration.subscribeThread",
            "orchestration.launchThread",
            "orchestration.getThreadProjection",
        ] {
            assert!(table.get(tag).is_some(), "{tag}");
        }

        let Some(Handler::Unary(dispatch)) = table.get("orchestration.dispatchCommand") else {
            panic!()
        };
        let create = json!({
            "type": "thread.create", "commandId": "c1", "threadId": "t1",
            "projectId": SqliteEngine::project_id_for("/tmp/p"), "title": "T",
            "modelSelection": {"instanceId": "claudeAgent", "model": "m"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null, "createdBy": "user", "creationSource": "web",
        });
        assert_eq!(
            dispatch(CallContext::default(), create).await,
            Ok(json!({"sequence": 2}))
        );
        let Err(Failure::Fail(error)) = dispatch(
            CallContext::default(),
            json!({"type": "thread.stop", "commandId": "c2", "threadId": "nope"}),
        )
        .await
        else {
            panic!("expected a typed failure")
        };
        assert_eq!(error["_tag"], "OrchestrationV2DispatchCommandError");

        let Some(Handler::Stream(subscribe)) = table.get("orchestration.subscribeThread") else {
            panic!()
        };
        let mut items = subscribe(
            CallContext::default(),
            json!({"threadId": "t1", "requestCompletionMarker": true}),
        )
        .await
        .unwrap();
        assert_eq!(items.recv().await.unwrap().unwrap()["kind"], "snapshot");
        assert_eq!(
            items.recv().await.unwrap().unwrap(),
            json!({"kind": "synchronized"})
        );
        let missing = subscribe(CallContext::default(), json!({"threadId": "nope"})).await;
        assert!(matches!(missing, Err(Failure::Fail(_))));

        // Every engine read answers in its contract type (a mismatch would be a defect).
        for (tag, input) in [
            ("orchestration.getArchivedShellSnapshot", json!({})),
            (
                "orchestration.getOlderSettledThreads",
                json!({"before": {"settledAt": "2030-01-01T00:00:00.000Z"}, "limit": 5}),
            ),
            (
                "orchestration.getThreadTitles",
                json!({"threadIds": ["t1"]}),
            ),
            (
                "orchestration.getThreadLinkMetadata",
                json!({"threadIds": ["t1"]}),
            ),
            ("orchestration.getThreadFamily", json!({"threadId": "t1"})),
            (
                "orchestration.getTurnItem",
                json!({"threadId": "t1", "itemId": "x"}),
            ),
            (
                "orchestration.getWorktreeThreadIds",
                json!({"worktreePath": "/tmp/p"}),
            ),
            (
                "orchestration.getNativeChildWork",
                json!({"threadId": "t1"}),
            ),
            (
                "orchestration.searchThread",
                json!({"threadId": "t1", "query": "T"}),
            ),
            ("orchestration.searchThreads", json!({"query": "TT"})),
            ("orchestration.forceStopThread", json!({"threadId": "t1"})),
        ] {
            let Some(Handler::Unary(read)) = table.get(tag) else {
                panic!("{tag} is registered")
            };
            if let Err(e) = read(CallContext::default(), input).await {
                panic!("{tag}: {e:?}");
            }
        }
        let family = {
            let Some(Handler::Unary(read)) = table.get("orchestration.getThreadFamily") else {
                panic!()
            };
            read(CallContext::default(), json!({"threadId": "t1"}))
                .await
                .unwrap()
        };
        assert_eq!(family["threads"][0]["id"], "t1");
        for (tag, input) in [
            (
                "orchestration.searchThreadStream",
                json!({"threadId": "t1", "query": "T"}),
            ),
            (
                "orchestration.subscribePromptSuggestion",
                json!({"threadId": "t1"}),
            ),
        ] {
            let Some(Handler::Stream(open)) = table.get(tag) else {
                panic!("{tag} is registered")
            };
            let mut items = open(CallContext::default(), input).await.unwrap();
            assert!(items.recv().await.unwrap().is_ok(), "{tag}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
