use super::*;

pub(super) async fn running_parent(f: &Fixture) -> (Value, Caller) {
    let mut c = Client::open(&f.service, client(true)).await;
    let parent = c
        .ok(
            "conn_thread_launch",
            json!({
                "projectId": project_id(), "title": "Parent", "message": "hang",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                "runtimeMode": "auto",
            }),
        )
        .await;
    let caller = Caller::Thread(ThreadCaller {
        thread_id: parent["threadId"].as_str().unwrap().to_owned(),
        provider_session_id: "handoff-session".into(),
        provider_instance_id: "claudeAgent".into(),
        subagent: false,
        preview: true,
        device: false,
    });
    (parent, caller)
}

#[tokio::test(flavor = "current_thread")]
async fn create_threads_inherits_checkout_records_timeline_and_retries() {
    let f = fixture("batch-threads");
    let (parent, caller) = running_parent(&f).await;
    let mut agent = Client::open(&f.service, caller).await;
    let input =
        json!({"threads": [{"title": "One"}, {"prompt": "hello"}, {}], "clientRequestId": "batch"});
    let first = agent.ok("create_threads", input.clone()).await;
    let retry = agent.ok("create_threads", input).await;
    assert_eq!(
        first["threads"][0]["threadId"],
        retry["threads"][0]["threadId"]
    );
    for (index, child) in first["threads"].as_array().unwrap().iter().enumerate() {
        let projection = f
            .service
            .config
            .engine
            .get_thread_projection(child["threadId"].as_str().unwrap().into())
            .await
            .unwrap();
        assert_eq!(projection["thread"]["projectId"], project_id());
        assert_eq!(
            projection["thread"]["lineage"]["relationshipToParent"],
            Value::Null
        );
        assert_eq!(projection["thread"]["runtimeMode"], "auto");
        assert_eq!(
            projection["runs"].as_array().unwrap().len(),
            usize::from(index == 1),
            "retry duplicated child {index}"
        );
    }
    let upgraded = json!({"threads":[{"prompt":"hang"}],"clientRequestId":"idle-upgrade"});
    agent
        .ok(
            "create_threads",
            json!({"threads":[{}],"clientRequestId":"idle-upgrade"}),
        )
        .await;
    let started = agent.ok("create_threads", upgraded.clone()).await;
    agent.ok("create_threads", upgraded).await;
    let projection = f
        .service
        .config
        .engine
        .get_thread_projection(started["threads"][0]["threadId"].as_str().unwrap().into())
        .await
        .unwrap();
    assert_eq!(projection["runs"].as_array().unwrap().len(), 1);
    assert_eq!(first["threads"][0]["status"], "idle");
    assert_eq!(first["threads"][2]["title"], "Parent thread 3");
    let parent = f
        .service
        .config
        .engine
        .get_thread_projection(parent["threadId"].as_str().unwrap().into())
        .await
        .unwrap();
    assert_eq!(
        parent["turnItems"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "thread_created")
            .count(),
        4
    );
    let (code, _) = agent
        .failure(
            "create_threads",
            json!({"threads":[{"runtimeMode":"full-access"}]}),
        )
        .await;
    assert_eq!(code, "runtime_mode_escalation_denied");

    // A retry with a prompt may not start an idle child its user raised above the caller.
    let idle = agent
        .ok(
            "create_threads",
            json!({"threads":[{}],"clientRequestId":"raised"}),
        )
        .await;
    let child = idle["threads"][0]["threadId"].as_str().unwrap().to_owned();
    f.service
        .config
        .engine
        .dispatch(
            conn_contract::from_json(json!({"type": "thread.runtime-mode.set",
                "commandId": "raise-child", "threadId": child, "runtimeMode": "full-access"}))
            .unwrap(),
        )
        .await
        .unwrap();
    let (code, _) = agent
        .failure(
            "create_threads",
            json!({"threads":[{"prompt":"go"}],"clientRequestId":"raised"}),
        )
        .await;
    assert_eq!(code, "runtime_mode_escalation_denied");
    let projection = f
        .service
        .config
        .engine
        .get_thread_projection(child.as_str().into())
        .await
        .unwrap();
    assert_eq!(projection["runs"].as_array().unwrap().len(), 0);
}

/// Two custom instances on fake providers that both list [`ALPHA`] and [`BETA`], so existing
/// admission accepts the original model on either instance when a batch is retried.
const EAST: &str = "studio-east";
const WEST: &str = "studio-west";
const ALPHA: &str = "model-alpha";
const BETA: &str = "model-beta";

/// A Station with the default Claude parent instance and the [`EAST`] and [`WEST`] instances.
struct BatchStation {
    f: Fixture,
    sessions: Vec<Arc<std::sync::atomic::AtomicUsize>>,
    calls: Vec<Arc<std::sync::Mutex<Vec<String>>>>,
}

/// What a batch retry must not add: child threads, child runs, child messages, provider
/// sessions and turn starts on the custom instances, and parent timeline records.
#[derive(Debug, PartialEq)]
struct BatchWork {
    threads: u64,
    runs: usize,
    messages: usize,
    sessions: usize,
    starts: usize,
    recorded: usize,
}

fn batch_station(name: &str) -> BatchStation {
    let models = json!([
        {"slug": ALPHA, "name": ALPHA, "isCustom": true},
        {"slug": BETA, "name": BETA, "isCustom": true},
    ]);
    let east = FakeProvider::new(EAST);
    let west = FakeProvider::new(WEST);
    let sessions = vec![east.sessions.clone(), west.sessions.clone()];
    let calls = vec![east.calls.clone(), west.calls.clone()];
    let mut listed = default_listing();
    listed.push(listing(
        EAST,
        "claudeAgent",
        "authenticated",
        models.clone(),
    ));
    listed.push(listing(WEST, "claudeAgent", "authenticated", models));
    let f = fixture_with_providers(
        name,
        None,
        vec![
            Arc::new(FakeProvider::new("claudeAgent")),
            Arc::new(east),
            Arc::new(west),
        ],
        listed,
        None,
    );
    BatchStation { f, sessions, calls }
}

impl BatchStation {
    async fn work(&self, c: &mut Client<'_>, parent: &Value, child: &str) -> BatchWork {
        let listed = c
            .ok(
                "conn_thread_list",
                json!({"projectId": project_id(), "limit": 1}),
            )
            .await;
        let child = projection_of(&self.f, child).await;
        let parent = projection_of(&self.f, parent["threadId"].as_str().unwrap()).await;
        BatchWork {
            threads: listed["total"].as_u64().unwrap(),
            runs: child["runs"].as_array().unwrap().len(),
            messages: child["messages"].as_array().unwrap().len(),
            sessions: self
                .sessions
                .iter()
                .map(|s| s.load(std::sync::atomic::Ordering::SeqCst))
                .sum(),
            starts: self
                .calls
                .iter()
                .flat_map(|calls| calls.lock().unwrap().clone())
                .filter(|call| call.starts_with("start "))
                .count(),
            recorded: parent["turnItems"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|i| i["type"] == "thread_created")
                .count(),
        }
    }
}

/// Configures `thread` to run [`BETA`] on [`WEST`] next, without sending, and checks the saved
/// thread shows it.
async fn configure_west_beta(s: &BatchStation, c: &mut Client<'_>, thread: &str) -> Value {
    let beta = json!({"instanceId": WEST, "model": BETA});
    c.ok(
        "conn_thread_configure",
        json!({"threadId": thread, "modelSelection": beta}),
    )
    .await;
    let saved = projection_of(&s.f, thread).await;
    assert_eq!(saved["thread"]["modelSelection"]["instanceId"], WEST);
    assert_eq!(saved["thread"]["modelSelection"]["model"], BETA);
    saved["thread"]["modelSelection"].clone()
}

/// A batch retried after its thread's next model changed reports the model its stored run
/// used, not the thread's next choice. The retry adds no work, and the next turn uses the new
/// choice.
#[tokio::test(flavor = "current_thread")]
async fn batch_replay_reports_original_run_selection() {
    let s = batch_station("batch-replay-selection");
    let (parent, caller) = running_parent(&s.f).await;
    let mut agent = Client::open(&s.f.service, caller).await;
    let mut user = Client::open(&s.f.service, client(true)).await;
    let input = json!({
        "threads": [{"prompt": "hello", "target": {"providerInstanceId": EAST, "model": ALPHA}}],
        "clientRequestId": "replay-selection",
    });
    let first = agent.ok("create_threads", input.clone()).await;
    let made = &first["threads"][0];
    let thread = made["threadId"].as_str().unwrap().to_owned();
    settle(
        &mut user,
        &json!({"threadId": thread, "runId": made["runId"]}),
    )
    .await;
    assert_eq!(
        (&made["providerInstanceId"], &made["model"]),
        (&json!(EAST), &json!(ALPHA))
    );
    let stored = projection_of(&s.f, &thread).await["runs"][0].clone();
    assert_eq!(stored["id"], made["runId"]);
    assert_eq!(stored["status"], "completed");
    assert_eq!(stored["modelSelection"]["instanceId"], EAST);
    assert_eq!(stored["modelSelection"]["model"], ALPHA);

    let beta = configure_west_beta(&s, &mut user, &thread).await;
    let before = s.work(&mut user, &parent, &thread).await;
    assert_eq!((before.runs, before.messages, before.starts), (1, 2, 1));

    let retry = agent.ok("create_threads", input).await;
    assert_eq!(retry["threads"].as_array().unwrap().len(), 1, "{retry}");
    let replayed = &retry["threads"][0];
    assert_eq!(replayed["threadId"], thread.as_str());
    assert_eq!(replayed["runId"], stored["id"]);
    assert_eq!(replayed["status"], "completed");
    assert_eq!(
        (&replayed["providerInstanceId"], &replayed["model"]),
        (&json!(EAST), &json!(ALPHA)),
        "the retry paired run {} with the thread's next choice: {replayed}",
        stored["id"]
    );
    assert_eq!(s.work(&mut user, &parent, &thread).await, before);
    let after = projection_of(&s.f, &thread).await;
    assert_eq!(after["runs"][0], stored);
    assert_eq!(after["thread"]["modelSelection"], beta);

    let sent = user
        .ok(
            "conn_thread_send",
            json!({"threadId": thread, "message": "next"}),
        )
        .await;
    settle(
        &mut user,
        &json!({"threadId": thread, "runId": sent["runId"]}),
    )
    .await;
    let next = projection_of(&s.f, &thread).await;
    let runs = next["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(runs[0], stored);
    assert_eq!(runs[1]["id"], sent["runId"]);
    assert_eq!(runs[1]["modelSelection"]["instanceId"], WEST);
    assert_eq!(runs[1]["modelSelection"]["model"], BETA);
}

/// A retried batch whose only run failed reports that failure with the run's stored selection,
/// and a retried idle, message-free batch reports the thread's current choice without work.
#[tokio::test(flavor = "current_thread")]
async fn batch_replay_reports_failed_run_and_idle_current_choice() {
    let s = batch_station("batch-replay-failed-idle");
    let (parent, caller) = running_parent(&s.f).await;
    let mut agent = Client::open(&s.f.service, caller).await;
    let mut user = Client::open(&s.f.service, client(true)).await;
    let alpha = json!({"providerInstanceId": EAST, "model": ALPHA});

    let failing = json!({"threads": [{"prompt": "fail", "target": alpha}], "clientRequestId": "replay-failed"});
    let first = agent.ok("create_threads", failing.clone()).await;
    let made = &first["threads"][0];
    let thread = made["threadId"].as_str().unwrap().to_owned();
    let waited = user
        .ok(
            "conn_thread_wait",
            json!({"threadId": thread, "runId": made["runId"], "timeoutMs": 10_000}),
        )
        .await;
    assert_eq!(waited["status"], "failed", "{waited}");
    let stored = projection_of(&s.f, &thread).await["runs"][0].clone();
    assert_eq!(stored["status"], "failed");
    assert_eq!(stored["modelSelection"]["instanceId"], EAST);
    assert_eq!(stored["modelSelection"]["model"], ALPHA);
    let beta = configure_west_beta(&s, &mut user, &thread).await;
    let before = s.work(&mut user, &parent, &thread).await;
    let retry = agent.ok("create_threads", failing).await;
    let replayed = &retry["threads"][0];
    assert_eq!(
        (
            &replayed["threadId"],
            &replayed["runId"],
            &replayed["status"]
        ),
        (&json!(thread), &stored["id"], &json!("failed"))
    );
    assert_eq!(
        (&replayed["providerInstanceId"], &replayed["model"]),
        (&json!(EAST), &json!(ALPHA)),
        "{replayed}"
    );
    assert_eq!(s.work(&mut user, &parent, &thread).await, before);
    let after = projection_of(&s.f, &thread).await;
    assert_eq!(after["runs"][0], stored);
    assert_eq!(after["thread"]["modelSelection"], beta);

    let idle = json!({"threads": [{"target": alpha}], "clientRequestId": "replay-idle"});
    let first = agent.ok("create_threads", idle.clone()).await;
    let thread = first["threads"][0]["threadId"].as_str().unwrap().to_owned();
    assert_eq!(first["threads"][0]["model"], ALPHA);
    configure_west_beta(&s, &mut user, &thread).await;
    let before = s.work(&mut user, &parent, &thread).await;
    assert_eq!((before.runs, before.messages), (0, 0));
    let retry = agent.ok("create_threads", idle).await;
    let replayed = &retry["threads"][0];
    assert_eq!(replayed["threadId"], thread.as_str());
    assert_eq!(replayed["runId"], Value::Null);
    assert_eq!(replayed["status"], "idle");
    assert_eq!(
        (&replayed["providerInstanceId"], &replayed["model"]),
        (&json!(WEST), &json!(BETA)),
        "{replayed}"
    );
    assert_eq!(s.work(&mut user, &parent, &thread).await, before);
}

#[tokio::test(flavor = "current_thread")]
async fn attachment_upload_is_owned_by_preparing_caller() {
    let f = fixture("upload-owner");
    let mut c = Client::open(&f.service, client(true)).await;
    let upload = c.ok("conn_attachment_prepare_upload", json!({"upload":{"type":"file", "name":"a.txt", "mimeType":"text/plain", "sizeBytes":3}})).await;
    assert!(
        upload["attachmentId"]
            .as_str()
            .unwrap()
            .starts_with("pending-")
    );
    let mut other = Client::open(
        &f.service,
        Caller::Client(ClientCaller {
            session_id: "other".into(),
            max_runtime_mode: Some("full-access"),
            ..ClientCaller::default()
        }),
    )
    .await;
    assert_eq!(
        other
            .failure(
                "conn_attachment_discard",
                json!({"attachmentId":upload["attachmentId"]})
            )
            .await
            .0,
        "invalid_request"
    );
    c.ok(
        "conn_attachment_discard",
        json!({"attachmentId":upload["attachmentId"]}),
    )
    .await;
    assert_eq!(
        c.failure(
            "conn_attachment_discard",
            json!({"attachmentId":upload["attachmentId"]})
        )
        .await
        .0,
        "invalid_request"
    );
    let mut reader = Client::open(&f.service, client(false)).await;
    assert_eq!(
        reader
            .failure(
                "conn_attachment_prepare_upload",
                json!({"upload":{"name":"a.png", "mimeType":"image/png", "sizeBytes":3}})
            )
            .await
            .0,
        "capability_denied"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn worktree_status_is_readable_after_caller_stops_and_hidden_outside() {
    let f = fixture("worktree-status");
    let mut c = Client::open(&f.service, client(true)).await;
    for tool in [
        "create_threads",
        "conn_worktree_status",
        "conn_worktree_handoff",
    ] {
        not_offered(&mut c, tool, json!({})).await;
    }
    let (parent, caller) = running_parent(&f).await;
    c.ok(
        "conn_thread_interrupt",
        json!({"threadId":parent["threadId"]}),
    )
    .await;
    c.ok(
        "conn_thread_wait",
        json!({"threadId":parent["threadId"],"timeoutMs":10000}),
    )
    .await;
    let mut agent = Client::open(&f.service, caller).await;
    let status = agent.ok("conn_worktree_status", json!({})).await;
    assert_eq!(status["attached"], false);
    assert_eq!(status["projectWorkspaceRoot"], ROOT);
    assert_eq!(status["defaultStartFromOrigin"], true);
}

pub(super) struct FilesHost(pub Arc<conn_files::Files>);
impl conn_engine::EngineHost for FilesHost {
    fn claim_attachments(
        &self,
        thread: String,
        attachments: Value,
    ) -> conn_engine::BoxFuture<'_, Result<Value, String>> {
        let files = self.0.clone();
        Box::pin(async move {
            let list: Vec<conn_contract::ChatAttachment> =
                conn_contract::from_json(attachments).map_err(|e| e.to_string())?;
            tokio::task::spawn_blocking(move || {
                files
                    .attachments
                    .claim_all(&thread, &list)
                    .map(|list| conn_contract::to_json(&list))
            })
            .await
            .map_err(|e| e.to_string())?
        })
    }
}

pub(super) fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

pub(super) async fn git_project(f: &Fixture) -> PathBuf {
    let root = f.dir.join("repo");
    let path = root.clone();
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&path).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            git(&path, &args);
        }
    })
    .await
    .unwrap();
    f.service
        .config
        .engine
        .call(
            "projects.mutate",
            json!({"type":"project.update","projectId":project_id(),"workspaceRoot":root}),
        )
        .await
        .unwrap();
    root
}

#[tokio::test(flavor = "current_thread")]
async fn attachments_claim_bytes_reuse_canonical_metadata_and_refuse_foreign_ids() {
    let f = fixture("attachment-send");
    let (parent, caller) = running_parent(&f).await;
    let mut agent = Client::open(&f.service, caller).await;
    let prepared = agent.ok("conn_attachment_prepare_upload",json!({"upload":{"type":"file","name":"note.txt","mimeType":"text/plain","sizeBytes":3}})).await;
    let files = f.service.config.files.clone().unwrap();
    let id = prepared["attachmentId"].as_str().unwrap().to_owned();
    let token = prepared["relativeUrl"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap();
    let claims = files
        .attachments
        .verify_upload(&files.signer, token, conn_files::attachments::now_ms())
        .unwrap();
    let (part, target) = files.attachments.upload_paths(&claims).unwrap();
    std::fs::write(&part, b"abc").unwrap();
    assert!(matches!(
        files
            .attachments
            .publish_upload(&part, &target, 3, claims.size_bytes),
        conn_files::attachments::UploadOutcome::Stored
    ));
    f.service.config.engine.dispatch(conn_contract::from_json(json!({
        "type":"thread.create","commandId":"attachment-first-message","threadId":"atomic-attachments",
        "projectId":project_id(),"title":"Atomic attachment","modelSelection":{"instanceId":"claudeAgent","model":"claude-haiku-5-5"},
        "runtimeMode":"auto","interactionMode":"default","branch":null,"worktreePath":null,"createdBy":"agent","creationSource":"mcp",
        "initialMessage":{"messageId":"atomic-file","text":"hello","attachments":[{"type":"file","id":id,"name":"note.txt","mimeType":"text/plain","sizeBytes":3}]},
    })).unwrap()).await.unwrap();
    let atomic = f
        .service
        .config
        .engine
        .get_thread_projection("atomic-attachments".into())
        .await
        .unwrap();
    assert_ne!(atomic["messages"][0]["attachments"][0]["id"], id);
    assert!(
        files
            .attachments
            .resolve(
                atomic["messages"][0]["attachments"][0]["id"]
                    .as_str()
                    .unwrap()
            )
            .is_some()
    );
    let duplicate =
        json!({"type":"file","id":id,"name":"note.txt","mimeType":"text/plain","sizeBytes":3});
    assert_eq!(
        agent
            .failure(
                "conn_thread_send_attachments",
                json!({"attachments":[duplicate.clone(),duplicate]})
            )
            .await,
        (
            "orchestration_error".into(),
            "Duplicate attachment ids are not allowed.".into()
        )
    );
    let images: Vec<_> = (0..2).map(|n|json!({"type":"file","id":format!("pending-00000000-0000-4000-8000-{n:012}"),"name":"photo.png","mimeType":"image/png","sizeBytes":50*1024*1024})).collect();
    assert_eq!(agent.failure("conn_thread_send_attachments", json!({"attachments":images})).await,
        ("orchestration_error".into(), "Images can total up to 80 MiB per message or question response. Use smaller images or send fewer at once.".into()));
    let result = agent.ok("conn_thread_send_attachments",json!({"attachments":[{"type":"file","id":id,"name":"note.txt","mimeType":"text/plain","sizeBytes":3}]})).await;
    let projection = f
        .service
        .config
        .engine
        .get_thread_projection(parent["threadId"].as_str().unwrap().into())
        .await
        .unwrap();
    let message = projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == result["messageId"])
        .unwrap();
    let attachment = &message["attachments"][0];
    assert_ne!(attachment["id"], id);
    assert_eq!(
        crate::lock(&f.service.upload_owners).pending_count(),
        0,
        "claimed owners consume pending capacity"
    );
    assert_eq!(message["senderThreadId"], parent["threadId"]);
    let stored = files
        .attachments
        .resolve(attachment["id"].as_str().unwrap())
        .unwrap();
    assert_eq!(std::fs::read(stored.path).unwrap(), b"abc");
    let mut tampered = attachment.clone();
    tampered["name"] = json!("forged.txt");
    // Steering may end the parent; its paired client can still reuse the attachments.
    let mut outside = Client::open(&f.service, client(true)).await;
    let reused = outside
        .ok(
            "conn_thread_send_attachments",
            json!({"threadId":parent["threadId"],"attachments":[tampered]}),
        )
        .await;
    let projection = f
        .service
        .config
        .engine
        .get_thread_projection(parent["threadId"].as_str().unwrap().into())
        .await
        .unwrap();
    let message = projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == reused["messageId"])
        .unwrap();
    assert_eq!(message["attachments"][0]["name"], "note.txt");
    let mut foreign = attachment.clone();
    foreign["id"] = json!("other-00000000-0000-4000-8000-000000000001-txt");
    assert_eq!(
        outside
            .failure(
                "conn_thread_send_attachments",
                json!({"threadId":parent["threadId"],"attachments":[foreign]})
            )
            .await
            .0,
        "invalid_request"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn handoff_moves_thread_ends_old_run_and_resumes_in_worktree() {
    let f = fixture("handoff-resume");
    let root = git_project(&f).await;
    let (parent, caller) = running_parent(&f).await;
    let mut agent = Client::open(&f.service, caller).await;
    let moved = agent.ok("conn_worktree_handoff",json!({"branch":"feature/handoff","startFromOrigin":false,"continuationPrompt":"write handoff-proof.txt hello"})).await;
    assert_eq!(moved["startedFromOrigin"], false);
    assert_eq!(moved["setupScript"]["status"], "no-script");
    assert_eq!(moved["continuation"]["status"], "scheduled");
    let status = agent.ok("conn_worktree_status", json!({})).await;
    assert_eq!(status["branch"], "feature/handoff");
    assert_eq!(status["worktreePath"], moved["worktreePath"]);
    assert_eq!(
        status["projectWorkspaceRoot"],
        root.to_string_lossy().as_ref()
    );
    let refs = agent.ok("conn_worktree_list", json!({})).await;
    assert!(
        refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "feature/handoff" && r["worktreePath"] == moved["worktreePath"])
    );
    let mut c = Client::open(&f.service, client(true)).await;
    c.ok(
        "conn_thread_wait",
        json!({"threadId":parent["threadId"],"timeoutMs":10000}),
    )
    .await;
    let projection = f
        .service
        .config
        .engine
        .get_thread_projection(parent["threadId"].as_str().unwrap().into())
        .await
        .unwrap();
    assert_eq!(projection["runs"][0]["status"], "completed");
    assert_eq!(projection["runs"][1]["status"], "completed");
    assert_eq!(
        std::fs::read_to_string(
            PathBuf::from(moved["worktreePath"].as_str().unwrap()).join("handoff-proof.txt")
        )
        .unwrap(),
        "hello\n"
    );
    assert!(!root.join("handoff-proof.txt").exists());
    // A second handoff must not leave a second branch or checkout.
    let error = agent
        .failure("conn_worktree_handoff", json!({"branch":"feature/again"}))
        .await;
    assert_eq!(error.0, "parent_not_active");
    c.ok(
        "conn_thread_organize",
        json!({"threadId":parent["threadId"],"action":"archive"}),
    )
    .await;
    assert!(PathBuf::from(moved["worktreePath"].as_str().unwrap()).exists());
}

#[tokio::test(flavor = "current_thread")]
async fn nested_inputs_validate_before_access_and_trim_as_t3() {
    let f = fixture("handoff-input");
    let (_, caller) = running_parent(&f).await;
    let mut agent = Client::open(&f.service, caller).await;
    for (tool, input, path, expected) in [
        (
            "conn_worktree_list",
            json!({"threadId":" "}),
            "[\"threadId\"]",
            "a non-blank string",
        ),
        (
            "conn_worktree_list",
            json!({"query":"x".repeat(257)}),
            "[\"query\"]",
            "a value with a length of at most 256",
        ),
        (
            "create_threads",
            json!({"threads":[{"title":" "}]}),
            "[\"threads\"][0][\"title\"]",
            "a non-blank string",
        ),
        (
            "create_threads",
            json!({"threads":[{"prompt":"x".repeat(120001)}]}),
            "[\"threads\"][0][\"prompt\"]",
            "a value with a length of at most 120000",
        ),
        (
            "conn_worktree_handoff",
            json!({"branch":" "}),
            "[\"branch\"]",
            "a non-blank string",
        ),
        (
            "conn_attachment_prepare_upload",
            json!({"upload":{"name":"shot.png","mimeType":"image/png","sizeBytes":0}}),
            "[\"upload\"][\"sizeBytes\"]",
            "a value greater than or equal to 1",
        ),
    ] {
        let reply = agent
            .request("tools/call", json!({"name":tool,"arguments":input}))
            .await;
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
        assert_eq!(
            reply["error"]["message"],
            format!("Invalid parameters for tool '{tool}': Expected {expected}\n  at {path}")
        );
    }
    let created = agent.ok("create_threads",json!({"threads":[{"title":"  Trim me  ","target":{"providerInstanceId":" claudeAgent "}}]})).await;
    assert_eq!(created["threads"][0]["title"], "Trim me");
    let omitted = agent
        .ok(
            "create_threads",
            json!({"threads":[{"title":null,"target":{"providerInstanceId":null}}]}),
        )
        .await;
    assert_eq!(omitted["threads"][0]["title"], "Parent thread 1");
}

#[tokio::test(flavor = "current_thread")]
async fn metadata_binding_rejects_stale_worktrees_and_keeps_idle_continuations() {
    let f = fixture("handoff-cas");
    let mut outside = Client::open(&f.service, client(true)).await;
    let idle = outside
        .ok(
            "conn_thread_launch",
            json!({"projectId":project_id(),"title":"Idle"}),
        )
        .await;
    let thread = idle["threadId"].as_str().unwrap();
    let dispatch = |value| {
        f.service
            .config
            .engine
            .dispatch(conn_contract::from_json(value).unwrap())
    };
    assert!(dispatch(json!({"type":"thread.metadata.update","commandId":"stale","threadId":thread,"worktreePath":"/ignored","expectedWorktreePath":"/stale"})).await.is_err());
    // The continuation runs in the new folder, which must exist (`ProviderWorkspaceMissingError`).
    let new = f.dir.join("new").to_string_lossy().into_owned();
    std::fs::create_dir_all(&new).unwrap();
    dispatch(json!({"type":"thread.metadata.update","commandId":"idle-move","threadId":thread,"branch":"feature","worktreePath":new,"expectedWorktreePath":null,"continuation":{"messageId":"resume-idle","text":"hello"}})).await.unwrap();
    let ended = outside
        .ok(
            "conn_thread_wait",
            json!({"threadId":thread,"timeoutMs":10000}),
        )
        .await;
    assert_eq!(ended["status"], "completed");
    let projection = f
        .service
        .config
        .engine
        .get_thread_projection(thread.into())
        .await
        .unwrap();
    assert_eq!(projection["runs"].as_array().unwrap().len(), 1);
    assert_eq!(projection["thread"]["worktreePath"], json!(new));
}

#[tokio::test(flavor = "current_thread")]
async fn handoff_setup_runs_in_a_thread_terminal_with_the_project_environment() {
    let mut f = fixture("handoff-setup");
    let shell = f.dir.join("shell");
    conn_support::test_util::executable(
        &shell,
        "#!/bin/sh\nexport HISTFILE=/dev/null PS1='\x1b[?2004h'\nexec /bin/sh \"$@\"\n",
    )
    .unwrap();
    let terminals = conn_terminal::TerminalManager::new(conn_terminal::TerminalConfig {
        shells: vec![shell.to_string_lossy().into_owned()],
        ..Default::default()
    });
    Arc::get_mut(&mut f.service)
        .unwrap()
        .config
        .worktrees
        .as_mut()
        .unwrap()
        .terminals = Some(terminals.clone());
    let root = git_project(&f).await;
    f.service.config.engine.call("projects.mutate",json!({"type":"project.update","commandId":"setup-script","projectId":project_id(),"scripts":[{"id":"setup","name":"Install","icon":"play","command":"printf '%s\\n%s\\n' \"$T3CODE_PROJECT_ROOT\" \"$T3CODE_WORKTREE_PATH\" > setup-proof.txt; printf 'SETUP-%s\\n' done","runOnWorktreeCreate":true}]})).await.unwrap();
    let (parent, caller) = running_parent(&f).await;
    let thread = parent["threadId"].as_str().unwrap();
    let mut agent = Client::open(&f.service, caller).await;
    let moved = agent
        .ok(
            "conn_worktree_handoff",
            json!({"branch":"feature/setup","startFromOrigin":false}),
        )
        .await;
    assert_eq!(
        moved["setupScript"],
        json!({"status":"started","scriptName":"Install","terminalId":"setup-setup"})
    );
    let mut output = terminals
        .observe(
            conn_contract::from_json(json!({"threadId":thread,"terminalId":"setup-setup"}))
                .unwrap(),
        )
        .unwrap();
    let mut text = String::new();
    loop {
        match output.next().await {
            conn_contract::TerminalAttachStreamEvent::Output(event) => text.push_str(&event.data),
            conn_contract::TerminalAttachStreamEvent::Snapshot(event) => {
                text.push_str(&event.snapshot.history)
            }
            _ => {}
        }
        if text.contains("SETUP-done") {
            break;
        }
    }
    let path = moved["worktreePath"].as_str().unwrap();
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(path).join("setup-proof.txt")).unwrap(),
        format!("{}\n{path}\n", root.display())
    );
    std::fs::remove_file(PathBuf::from(path).join("setup-proof.txt")).unwrap();
    terminals.close(
        conn_contract::from_json(json!({"threadId":thread,"terminalId":"setup-setup"})).unwrap(),
    );
    let shell = f.service.config.engine.shell_snapshot().await.unwrap();
    let project = shell["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == project_id())
        .unwrap();
    f.service
        .run_worktree_setup(thread, path, project)
        .await
        .unwrap();
    let mut output = terminals
        .observe(
            conn_contract::from_json(json!({"threadId":thread,"terminalId":"setup-setup"}))
                .unwrap(),
        )
        .unwrap();
    let mut text = String::new();
    while !text.contains("SETUP-done") {
        match output.next().await {
            conn_contract::TerminalAttachStreamEvent::Output(event) => text.push_str(&event.data),
            conn_contract::TerminalAttachStreamEvent::Snapshot(event) => {
                text.push_str(&event.snapshot.history)
            }
            _ => {}
        }
    }
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(path).join("setup-proof.txt")).unwrap(),
        format!("{}\n{path}\n", root.display())
    );
    terminals.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn handoff_fetches_remote_base_and_list_falls_back_after_worktree_cleanup() {
    let f = fixture("handoff-origin");
    let root = git_project(&f).await;
    let source = root.clone();
    let remote = f.dir.join("remote.git");
    let remote_sha = tokio::task::spawn_blocking(move || {
        let sha = git(&source, &["rev-parse", "HEAD"]);
        git(
            &source,
            &[
                "clone",
                "--bare",
                source.to_str().unwrap(),
                remote.to_str().unwrap(),
            ],
        );
        git(
            &source,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(
            &source,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "local",
            ],
        );
        sha
    })
    .await
    .unwrap();
    let (parent, caller) = running_parent(&f).await;
    let mut agent = Client::open(&f.service, caller).await;
    assert_eq!(
        agent
            .failure("conn_worktree_handoff", json!({"branch":"main"}))
            .await
            .0,
        "invalid_request"
    );
    let moved = agent
        .ok(
            "conn_worktree_handoff",
            json!({"branch":"feature/origin","runSetupScript":false}),
        )
        .await;
    assert_eq!(moved["startedFromOrigin"], true);
    let path = PathBuf::from(moved["worktreePath"].as_str().unwrap());
    let head = conn_vcs::process::GitCommand::new("proof", &path, ["rev-parse", "HEAD"])
        .text()
        .await
        .unwrap();
    assert_eq!(head.trim(), remote_sha);
    conn_vcs::worktree::remove_worktree(&root, &path, conn_vcs::worktree::Removal::Force)
        .await
        .unwrap();
    let mut outside = Client::open(&f.service, client(false)).await;
    let refs = outside
        .ok("conn_worktree_list", json!({"threadId":format!("  {}  ",parent["threadId"].as_str().unwrap()),"query":"  main  "}))
        .await;
    assert_eq!(refs["isRepo"], true);
    assert!(
        refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "main")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_handoff_is_refused_and_a_raced_binding_rolls_back_git() {
    let f = fixture("handoff-race");
    let root = git_project(&f).await;
    let (parent, caller) = running_parent(&f).await;
    let (ready, release) = checkout_gate(&f, &root).await;
    let service = f.service.clone();
    let first_caller = caller.clone();
    let first = tokio::spawn(async move {
        let mut agent = Client::open(&service, first_caller).await;
        agent
            .failure(
                "conn_worktree_handoff",
                json!({"branch":"feature/race","startFromOrigin":false}),
            )
            .await
    });
    tokio::task::spawn_blocking(move || std::fs::read(ready).unwrap())
        .await
        .unwrap();
    let mut agent = Client::open(&f.service, caller).await;
    assert_eq!(
        agent
            .failure("conn_worktree_handoff", json!({"branch":"feature/second"}))
            .await
            .0,
        "handoff_in_progress"
    );
    f.service.config.engine.dispatch(conn_contract::from_json(json!({"type":"thread.metadata.update","commandId":"ui-move","threadId":parent["threadId"],"worktreePath":"/ui-moved","expectedWorktreePath":null})).unwrap()).await.unwrap();
    tokio::task::spawn_blocking(move || std::fs::write(release, b"go\n").unwrap())
        .await
        .unwrap();
    assert_eq!(first.await.unwrap().0, "already_in_worktree");
    assert!(
        !conn_vcs::repo::ref_exists(&root, "refs/heads/feature/race")
            .await
            .unwrap()
    );
    assert_eq!(
        conn_vcs::worktree::list_worktrees(&root)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "current_thread")]
async fn create_threads_checks_project_provider_policy_and_prefixes_dispatch_errors() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Policy(Arc<AtomicBool>);
    impl conn_engine::EngineHost for Policy {
        fn provider_instance_enabled(&self, _: Option<&str>, _: &str) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }
    let enabled = Arc::new(AtomicBool::new(true));
    let f = fixture_with_host("batch-policy", Some(Arc::new(Policy(enabled.clone()))));
    let (_, caller) = running_parent(&f).await;
    let mut agent = Client::open(&f.service, caller).await;
    let accepted = json!({"threads":[{"prompt":"hang"}],"clientRequestId":"accepted"});
    agent.ok("create_threads", accepted.clone()).await;
    agent
        .ok(
            "create_threads",
            json!({"threads":[{}],"clientRequestId":"idle-disabled"}),
        )
        .await;
    enabled.store(false, Ordering::SeqCst);
    for target in [json!({}), json!({"providerInstanceId":"claudeAgent"})] {
        assert_eq!(
            agent
                .failure("create_threads", json!({"threads":[{"target":target}]}))
                .await,
            (
                "invalid_request".into(),
                format!(
                    "Provider instance \"claudeAgent\" is disabled for project {}.",
                    project_id()
                )
            )
        );
    }
    agent.ok("create_threads", accepted).await;
    assert_eq!(
        agent
            .failure(
                "create_threads",
                json!({"threads":[{"prompt":"hang"}],"clientRequestId":"idle-disabled"})
            )
            .await
            .0,
        "invalid_request"
    );
    enabled.store(true, Ordering::SeqCst);
    let conflict = "thread:mcp:handoff-session:conflict:1";
    f.service.config.engine.dispatch(conn_contract::from_json(json!({"type":"thread.create","commandId":"conflict-existing","threadId":conflict,"projectId":project_id(),"title":"Existing","modelSelection":{"instanceId":"claudeAgent","model":"claude-haiku-5-5"},"runtimeMode":"auto","interactionMode":"default","branch":null,"worktreePath":null,"createdBy":"agent","creationSource":"mcp"})).unwrap()).await.unwrap();
    assert_eq!(
        agent
            .failure(
                "create_threads",
                json!({"threads":[{},{}],"clientRequestId":"conflict"})
            )
            .await,
        (
            "orchestration_error".into(),
            format!("Unable to create thread 2: Thread {conflict} already exists.")
        )
    );
}

async fn checkout_gate(f: &Fixture, root: &std::path::Path) -> (PathBuf, PathBuf) {
    let ready = f.dir.join("ready");
    let release = f.dir.join("release");
    let hook = root.join(".git/hooks/post-checkout");
    let (a, b, c) = (ready.clone(), release.clone(), hook);
    tokio::task::spawn_blocking(move || {
        assert!(
            std::process::Command::new("mkfifo")
                .args([&a, &b])
                .status()
                .unwrap()
                .success()
        );
        let quote = |p: &PathBuf| format!("'{}'", p.display().to_string().replace('\'', "'\\''"));
        conn_support::test_util::executable(
            &c,
            &format!(
                "#!/bin/sh\nprintf ready > {}\nread release < {}\n",
                quote(&a),
                quote(&b)
            ),
        )
        .unwrap();
    })
    .await
    .unwrap();
    (ready, release)
}

#[tokio::test(flavor = "current_thread")]
async fn handoff_reports_the_committed_continuation_when_the_caller_ends_during_checkout() {
    let f = fixture("handoff-delivery-race");
    let root = git_project(&f).await;
    let (parent, caller) = running_parent(&f).await;
    let (ready, release) = checkout_gate(&f, &root).await;
    let service = f.service.clone();
    let handoff = tokio::spawn(async move {
        let mut agent = Client::open(&service, caller).await;
        agent.ok("conn_worktree_handoff",json!({"branch":"feature/ended-caller","startFromOrigin":false,"continuationPrompt":"hang"})).await
    });
    tokio::task::spawn_blocking(move || std::fs::read(ready).unwrap())
        .await
        .unwrap();
    let mut outside = Client::open(&f.service, client(true)).await;
    outside
        .ok(
            "conn_thread_interrupt",
            json!({"threadId":parent["threadId"],"runId":parent["runId"]}),
        )
        .await;
    outside
        .ok(
            "conn_thread_wait",
            json!({"threadId":parent["threadId"],"runId":parent["runId"],"timeoutMs":10000}),
        )
        .await;
    tokio::task::spawn_blocking(move || std::fs::write(release, b"go\n").unwrap())
        .await
        .unwrap();
    let moved = handoff.await.unwrap();
    assert_eq!(
        moved["continuation"],
        json!({"status":"scheduled","delivery":"started"})
    );
}

/// T3 `cleanUpSettledThread` (`ThreadSettlementService.ts:700`): a settled thread's own
/// worktree runs the project's `runOnSettle` script in a fresh `settle-` terminal; a delegate
/// that shares its parent's checkout runs nothing. The host's settle effect, and its
/// once-per-settlement rule, are proven in `conn-server`'s `host.rs`.
#[tokio::test(flavor = "current_thread")]
async fn a_settled_worktree_thread_runs_its_settle_script_in_its_own_checkout() {
    let mut f = fixture("settle-script");
    let shell = f.dir.join("shell");
    conn_support::test_util::executable(
        &shell,
        "#!/bin/sh\nexport HISTFILE=/dev/null PS1='\x1b[?2004h'\nexec /bin/sh \"$@\"\n",
    )
    .unwrap();
    let terminals = conn_terminal::TerminalManager::new(conn_terminal::TerminalConfig {
        shells: vec![shell.to_string_lossy().into_owned()],
        ..Default::default()
    });
    Arc::get_mut(&mut f.service)
        .unwrap()
        .config
        .worktrees
        .as_mut()
        .unwrap()
        .terminals = Some(terminals.clone());
    git_project(&f).await;
    f.service.config.engine.call("projects.mutate",json!({"type":"project.update","commandId":"settle-script","projectId":project_id(),"scripts":[{"id":"finish","name":"Finish","icon":"play","command":"printf 'ran\\n' >> settle-runs.txt; printf 'SETTLE-%s\\n' done","runOnSettle":true,"runOnWorktreeCreate":false}]})).await.unwrap();
    let (parent, caller) = running_parent(&f).await;
    let thread = parent["threadId"].as_str().unwrap().to_owned();
    let mut agent = Client::open(&f.service, caller).await;
    let moved = agent
        .ok(
            "conn_worktree_handoff",
            json!({"branch":"feature/settle","startFromOrigin":false,"continuationPrompt":"hang"}),
        )
        .await;
    let path = PathBuf::from(moved["worktreePath"].as_str().unwrap());
    let mut operator = Client::open(&f.service, client(true)).await;
    operator
        .ok(
            "conn_thread_wait",
            json!({"threadId":thread,"runId":parent["runId"],"timeoutMs":10000}),
        )
        .await;
    until_provider_turn(&f, &thread).await;

    // A delegate in the parent's checkout: the checkout belongs to the parent.
    let child = agent
        .ok(
            "delegate_task",
            json!({"task":"done","mode":"wait","timeoutMs":5000}),
        )
        .await;
    let child_id = child["childThreadId"].as_str().unwrap().to_owned();
    let settle = |id: &str, n: u32| json!({"type":"thread.settle","commandId":format!("settle-{id}-{n}"),"threadId":id});
    // The committed `settledAt` names a settlement.
    let settled_at = |id: String| {
        let engine = f.service.config.engine.clone();
        async move {
            let p = engine
                .get_thread_projection(id.as_str().into())
                .await
                .unwrap();
            p["thread"]["settledAt"].as_str().unwrap().to_owned()
        }
    };
    dispatch(&f, settle(&child_id, 1)).await;
    let child_settlement = settled_at(child_id.clone()).await;
    assert_eq!(
        f.service
            .run_settle_script(&child_id, &child_settlement)
            .await,
        None
    );

    operator
        .ok("conn_thread_interrupt", json!({"threadId":thread}))
        .await;
    operator
        .ok(
            "conn_thread_wait",
            json!({"threadId":thread,"timeoutMs":10000}),
        )
        .await;
    dispatch(&f, settle(&thread, 1)).await;
    let first = settled_at(thread.clone()).await;
    let started = f
        .service
        .run_settle_script(&thread, &first)
        .await
        .expect("the settle script starts");
    assert_eq!(started["status"], "started");
    let terminal = started["terminalId"].as_str().unwrap();
    assert!(terminal.starts_with("settle-finish-"), "{terminal}");
    let mut output = terminals
        .observe(
            conn_contract::from_json(json!({"threadId":thread,"terminalId":terminal})).unwrap(),
        )
        .unwrap();
    // Exit 0: the script's terminal closes once its shell is idle again.
    let mut text = String::new();
    loop {
        match output.next().await {
            conn_contract::TerminalAttachStreamEvent::Output(event) => text.push_str(&event.data),
            conn_contract::TerminalAttachStreamEvent::Snapshot(event) => {
                text.push_str(&event.snapshot.history)
            }
            conn_contract::TerminalAttachStreamEvent::Closed(_) => break,
            _ => {}
        }
    }
    assert!(text.contains("SETTLE-done"), "{text}");
    let runs_file = path.join("settle-runs.txt");
    let runs = tokio::task::spawn_blocking(move || std::fs::read_to_string(runs_file).unwrap())
        .await
        .unwrap();
    assert_eq!(runs, "ran\n");
    // The same settlement's close again, as a restart requeues a close whose row had not
    // settled: the script started once already, so it does not start again.
    assert_eq!(f.service.run_settle_script(&thread, &first).await, None);

    // A new settlement whose script fails keeps its terminal for the user to read.
    dispatch(
        &f,
        json!({"type":"thread.unsettle","commandId":"unsettle-1","threadId":thread,"reason":"user"}),
    )
    .await;
    f.service.config.engine.call("projects.mutate",json!({"type":"project.update","commandId":"settle-script-2","projectId":project_id(),"scripts":[{"id":"finish","name":"Finish","icon":"play","command":"printf 'FAILED-%s\\n' now; exit 3","runOnSettle":true,"runOnWorktreeCreate":false}]})).await.unwrap();
    dispatch(&f, settle(&thread, 3)).await;
    // The undone settlement's cleanup, late, does nothing.
    assert_eq!(f.service.run_settle_script(&thread, &first).await, None);
    let second = settled_at(thread.clone()).await;
    assert_ne!(second, first);
    let started = f
        .service
        .run_settle_script(&thread, &second)
        .await
        .expect("the new settlement runs its script");
    let terminal = started["terminalId"].as_str().unwrap().to_owned();
    let observe = |terminal: &str| {
        terminals
            .observe(
                conn_contract::from_json(json!({"threadId":thread,"terminalId":terminal})).unwrap(),
            )
            .unwrap()
    };
    let mut output = observe(&terminal);
    let mut text = String::new();
    while !text.contains("FAILED-now") {
        match output.next().await {
            conn_contract::TerminalAttachStreamEvent::Output(event) => text.push_str(&event.data),
            conn_contract::TerminalAttachStreamEvent::Snapshot(event) => {
                text.push_str(&event.snapshot.history)
            }
            conn_contract::TerminalAttachStreamEvent::Closed(_) => panic!("closed: {text}"),
            _ => {}
        }
    }
    // A round trip through the same shell after the failure: it is still open.
    terminals
        .write(
            conn_contract::from_json(
                json!({"threadId":thread,"terminalId":terminal,"data":"echo STILL-$((40+2))\r"}),
            )
            .unwrap(),
            None,
        )
        .await
        .unwrap();
    while !text.contains("STILL-42") {
        match output.next().await {
            conn_contract::TerminalAttachStreamEvent::Output(event) => text.push_str(&event.data),
            conn_contract::TerminalAttachStreamEvent::Closed(_) => panic!("closed: {text}"),
            _ => {}
        }
    }
    assert!(
        terminals.list().iter().any(|t| t.terminal_id == terminal),
        "a failed settle script keeps its terminal"
    );
    terminals.shutdown().await;
}

/// A custom Codex model as the Station lists it, with its `reasoningEffort` choices.
/// `None` lists no option descriptors, as an older descriptor does.
fn codex_model(slug: &str, efforts: Option<&[&str]>) -> Value {
    let mut model = json!({"slug": slug, "name": slug, "isCustom": true});
    if let Some(efforts) = efforts {
        let choices: Vec<Value> = efforts
            .iter()
            .map(|e| json!({"id": e, "label": e}))
            .collect();
        model["capabilities"] = json!({"optionDescriptors": [{
            "id": "reasoningEffort", "label": "Reasoning", "type": "select", "options": choices,
        }]});
    }
    model
}

/// A Station with one ready Codex instance, `research-west`, on an isolated fake provider.
/// `models` is its live listing: a test changes it as discovery would.
struct CodexStation {
    f: Fixture,
    models: Arc<std::sync::Mutex<Vec<Value>>>,
    sessions: Arc<std::sync::atomic::AtomicUsize>,
    calls: Arc<std::sync::Mutex<Vec<String>>>,
}

fn codex_station(name: &str, models: Vec<Value>) -> CodexStation {
    let models = Arc::new(std::sync::Mutex::new(models));
    let provider = FakeProvider::new("research-west").with_driver("codex");
    let (sessions, calls) = (provider.sessions.clone(), provider.calls.clone());
    let listed = models.clone();
    let f = fixture_listing(
        name,
        None,
        vec![Arc::new(provider)],
        Arc::new(move || {
            let models = listed.lock().unwrap().clone();
            vec![listing(
                "research-west",
                "codex",
                "authenticated",
                json!(models),
            )]
        }),
        None,
        None,
    );
    CodexStation {
        f,
        models,
        sessions,
        calls,
    }
}

/// The work a station holds: threads listed, runs of each named thread, provider sessions
/// opened, and turns started.
#[derive(Debug, PartialEq)]
struct Work {
    threads: u64,
    runs: Vec<usize>,
    sessions: usize,
    starts: usize,
}

impl CodexStation {
    async fn work(&self, c: &mut Client<'_>, threads: &[&str]) -> Work {
        let listed = c
            .ok(
                "conn_thread_list",
                json!({"projectId": project_id(), "limit": 1}),
            )
            .await;
        let mut runs = Vec::new();
        for thread in threads {
            runs.push(
                projection_of(&self.f, thread).await["runs"]
                    .as_array()
                    .unwrap()
                    .len(),
            );
        }
        Work {
            threads: listed["total"].as_u64().unwrap(),
            runs,
            sessions: self.sessions.load(std::sync::atomic::Ordering::SeqCst),
            starts: self
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.starts_with("start "))
                .count(),
        }
    }

    /// The effort choices `orchestrator_capabilities` offers for `model`, in order.
    async fn advertised_efforts(&self, c: &mut Client<'_>, model: &str) -> Vec<Value> {
        let listed = c.ok("orchestrator_capabilities", json!({})).await;
        let provider = listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["providerInstanceId"] == "research-west")
            .unwrap_or_else(|| panic!("research-west is not offered: {listed}"))
            .clone();
        assert_eq!(provider["driverKind"], "codex", "{provider}");
        assert_eq!(provider["canRunChildTask"], true, "{provider}");
        let model = provider["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == model)
            .unwrap_or_else(|| panic!("{model} is not offered: {provider}"))
            .clone();
        model["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["id"] == "reasoningEffort")
            .map(|o| o["values"].as_array().unwrap().clone())
            .unwrap_or_default()
    }
}

fn codex_launch(key: &str, model: &str, options: Value) -> Value {
    json!({
        "projectId": project_id(), "title": key, "message": "hello", "clientRequestId": key,
        "modelSelection": {"instanceId": "research-west", "model": model, "options": options},
    })
}

/// Waits for a launched run to finish, so no turn is still starting when work is counted.
async fn settle(c: &mut Client<'_>, launched: &Value) {
    let waited = c
        .ok(
            "conn_thread_wait",
            json!({"threadId": launched["threadId"], "runId": launched["runId"], "timeoutMs": 10_000}),
        )
        .await;
    assert_eq!(waited["status"], "completed", "{waited}");
}

/// A Codex effort the model does not list is refused before any work starts, and the same
/// request ID then launches the corrected choice once.
#[tokio::test(flavor = "current_thread")]
async fn launch_rejects_unsupported_codex_effort() {
    let s = codex_station(
        "codex-effort",
        vec![
            codex_model("private-model", Some(&["low", "medium"])),
            codex_model("legacy-model", None),
            codex_model("empty-model", Some(&[])),
        ],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    assert_eq!(
        s.advertised_efforts(&mut c, "private-model").await,
        vec![json!("low"), json!("medium")]
    );

    let before = s.work(&mut c, &[]).await;
    for options in [
        json!({"reasoningEffort": "high"}),
        json!({" reasoningEffort ": " high "}),
        json!([{"id": "reasoningEffort", "value": "high"}]),
    ] {
        let (code, message) = c
            .failure(
                "conn_thread_launch",
                codex_launch("effort-1", "private-model", options.clone()),
            )
            .await;
        assert_eq!(code, "invalid_request", "{options}: {message}");
        for word in ["private-model", "high", "low", "medium"] {
            assert!(
                message.contains(word),
                "{options}: {word} missing: {message}"
            );
        }
        assert_eq!(s.work(&mut c, &[]).await, before, "{options} started work");
    }

    // The refusal did not take the request ID: the corrected request launches once.
    let corrected = codex_launch(
        "effort-1",
        "private-model",
        json!({"reasoningEffort": "medium"}),
    );
    let launched = c.ok("conn_thread_launch", corrected.clone()).await;
    settle(&mut c, &launched).await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let medium = json!({"instanceId": "research-west", "model": "private-model",
        "options": [{"id": "reasoningEffort", "value": "medium"}]});
    assert_eq!(launched["modelSelection"], medium);
    let saved = projection_of(&s.f, &thread).await;
    assert_eq!(saved["thread"]["modelSelection"], medium);
    assert_eq!(saved["runs"].as_array().unwrap().len(), 1);
    assert_eq!(saved["runs"][0]["id"], launched["runId"]);
    assert_eq!(saved["runs"][0]["modelSelection"], medium);
    let after = s.work(&mut c, &[&thread]).await;
    assert_eq!(
        after,
        Work {
            threads: before.threads + 1,
            runs: vec![1],
            sessions: before.sessions + 1,
            starts: before.starts + 1,
        }
    );
    // Its retry replays the run and starts nothing.
    let again = c.ok("conn_thread_launch", corrected).await;
    assert_eq!(
        (&again["threadId"], &again["runId"]),
        (&launched["threadId"], &launched["runId"])
    );
    assert_eq!(s.work(&mut c, &[&thread]).await, after);

    // Omitted effort, an older descriptor, and an empty choice list still launch.
    for (key, model, options) in [
        ("omitted", "private-model", json!({})),
        ("legacy", "legacy-model", json!({"reasoningEffort": "high"})),
        ("empty", "empty-model", json!({"reasoningEffort": "high"})),
    ] {
        let launched = c
            .ok("conn_thread_launch", codex_launch(key, model, options))
            .await;
        settle(&mut c, &launched).await;
        assert_eq!(launched["modelSelection"]["model"], model);
    }

    // Another environment's delegate launch meets the engine's admission as every launch does.
    let (code, message) = c
        .failure(
            crate::remote_tasks::DELEGATE_LAUNCH,
            json!({"projectId": project_id(), "title": "delegated", "message": "hello",
                "delegatedFrom": {"environmentId": "env-peer", "threadId": "parent-there", "title": "P"},
                "modelSelection": {"instanceId": "research-west", "model": "private-model",
                    "options": {"reasoningEffort": "high"}}}),
        )
        .await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(message.contains("\"high\""), "{message}");
}

/// A choice accepted while the model listed it still replays after discovery drops it; a
/// fresh request with it, or an idle launch's first message with it, is refused.
#[tokio::test(flavor = "current_thread")]
async fn accepted_codex_effort_replays_after_the_model_drops_it() {
    let s = codex_station(
        "codex-effort-stale",
        vec![codex_model(
            "private-model",
            Some(&["low", "medium", "high"]),
        )],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let high = json!({"reasoningEffort": "high"});
    let first = codex_launch("effort-a", "private-model", high.clone());
    let launched = c.ok("conn_thread_launch", first.clone()).await;
    settle(&mut c, &launched).await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let high_selection = json!([{"id": "reasoningEffort", "value": "high"}]);
    assert_eq!(
        projection_of(&s.f, &thread).await["runs"][0]["modelSelection"]["options"],
        high_selection
    );
    // An idle launch, made while high was listed, with no first message yet.
    let mut idle = codex_launch(
        "effort-idle",
        "private-model",
        json!({"reasoningEffort": "medium"}),
    );
    idle.as_object_mut().unwrap().remove("message");
    let idle_thread = c.ok("conn_thread_launch", idle).await["threadId"]
        .as_str()
        .unwrap()
        .to_owned();

    s.models.lock().unwrap()[0] = codex_model("private-model", Some(&["low", "medium"]));
    assert_eq!(
        s.advertised_efforts(&mut c, "private-model").await,
        vec![json!("low"), json!("medium")]
    );
    let before = s.work(&mut c, &[&thread, &idle_thread]).await;

    let (code, message) = c
        .failure(
            "conn_thread_launch",
            codex_launch("effort-b", "private-model", high.clone()),
        )
        .await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(message.contains("high"), "{message}");
    assert_eq!(s.work(&mut c, &[&thread, &idle_thread]).await, before);

    // The idle thread's first message would start a run: it is checked as new work.
    let (code, message) = c
        .failure(
            "conn_thread_launch",
            codex_launch("effort-idle", "private-model", high),
        )
        .await;
    assert_eq!(code, "invalid_request", "{message}");
    assert_eq!(s.work(&mut c, &[&thread, &idle_thread]).await, before);

    let replay = c.ok("conn_thread_launch", first).await;
    assert_eq!(
        (&replay["threadId"], &replay["runId"]),
        (&launched["threadId"], &launched["runId"])
    );
    let saved = projection_of(&s.f, &thread).await;
    assert_eq!(saved["runs"][0]["id"], launched["runId"]);
    assert_eq!(
        saved["runs"][0]["modelSelection"]["options"],
        high_selection
    );
    assert_eq!(s.work(&mut c, &[&thread, &idle_thread]).await, before);
}

/// The custom Claude instance the Claude launch tests list, with its own fake provider.
const CLAUDE_INSTANCE: &str = "claude-work";

/// A Claude model as the Station lists it: its `effort` choices (`None` lists no option
/// descriptors), and the boolean Ultracode toggle when `toggle` is set.
fn claude_model(slug: &str, efforts: Option<&[&str]>, toggle: bool) -> Value {
    let mut model = json!({"slug": slug, "name": slug, "isCustom": true});
    let Some(efforts) = efforts else {
        return model;
    };
    let choices: Vec<Value> = efforts
        .iter()
        .map(|e| json!({"id": e, "label": e}))
        .collect();
    let mut descriptors =
        vec![json!({"id": "effort", "label": "Effort", "type": "select", "options": choices})];
    if toggle {
        descriptors.push(json!({"id": "ultracode", "label": "Ultracode", "type": "boolean"}));
    }
    model["capabilities"] = json!({"optionDescriptors": descriptors});
    model
}

/// A Station with one ready Claude instance, [`CLAUDE_INSTANCE`], on an isolated fake
/// provider: the same harness as [`CodexStation`], with a `claudeAgent` driver. Its second
/// field holds the rest of the instance's full entry (`version`, `updateRequiredModels`) and
/// any further entries in the listing; its third records each worktree provisioning call.
struct ClaudeStation(
    CodexStation,
    Arc<std::sync::Mutex<Value>>,
    Arc<WorktreeHost>,
);

fn claude_station(name: &str, models: Vec<Value>) -> ClaudeStation {
    let models = Arc::new(std::sync::Mutex::new(models));
    let entry = Arc::new(std::sync::Mutex::new(json!({})));
    let host = Arc::new(WorktreeHost::default());
    let provider = FakeProvider::new(CLAUDE_INSTANCE);
    let (sessions, calls) = (provider.sessions.clone(), provider.calls.clone());
    let (listed, extra) = (models.clone(), entry.clone());
    let f = fixture_listing(
        name,
        Some(host.clone()),
        vec![Arc::new(provider)],
        Arc::new(move || {
            let models = listed.lock().unwrap().clone();
            let mut claude = listing(
                CLAUDE_INSTANCE,
                "claudeAgent",
                "authenticated",
                json!(models),
            );
            let extra = extra.lock().unwrap().clone();
            for (key, value) in extra.as_object().into_iter().flatten() {
                if key != "others" {
                    claude[key] = value.clone();
                }
            }
            let mut listed = vec![claude];
            listed.extend(extra["others"].as_array().into_iter().flatten().cloned());
            listed
        }),
        None,
        None,
    );
    ClaudeStation(
        CodexStation {
            f,
            models,
            sessions,
            calls,
        },
        entry,
        host,
    )
}

impl ClaudeStation {
    /// Sets the rest of the instance's full entry, as a status probe would.
    fn set_entry(&self, entry: Value) {
        *self.1.lock().unwrap() = entry;
    }

    /// The worktree provisioning calls the engine made.
    fn provisioned(&self) -> usize {
        self.2.requests.lock().unwrap().len()
    }

    async fn work(&self, c: &mut Client<'_>, threads: &[&str]) -> Work {
        self.0.work(c, threads).await
    }

    /// The model's options as `orchestrator_capabilities` offers them, by option id.
    async fn advertised(&self, c: &mut Client<'_>, model: &str, option: &str) -> Vec<Value> {
        let listed = c.ok("orchestrator_capabilities", json!({})).await;
        let provider = listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["providerInstanceId"] == CLAUDE_INSTANCE)
            .unwrap_or_else(|| panic!("{CLAUDE_INSTANCE} is not offered: {listed}"))
            .clone();
        assert_eq!(provider["driverKind"], "claudeAgent", "{provider}");
        let model = provider["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == model)
            .unwrap_or_else(|| panic!("{model} is not offered: {provider}"))
            .clone();
        model["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["id"] == option)
            .map(|o| o["values"].as_array().unwrap().clone())
            .unwrap_or_default()
    }

    /// The fake provider's turn starts for `run`.
    fn starts_of(&self, run: &Value) -> Vec<String> {
        let run = run.as_str().unwrap_or_default();
        self.0
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.starts_with("start ") && call.ends_with(run))
            .cloned()
            .collect()
    }
}

fn claude_launch(key: &str, model: &str, options: Value, message: Option<&str>) -> Value {
    let mut launch = json!({
        "projectId": project_id(), "title": key, "clientRequestId": key,
        "modelSelection": {"instanceId": CLAUDE_INSTANCE, "model": model, "options": options},
    });
    if let Some(message) = message {
        launch["message"] = json!(message);
    }
    launch
}

fn claude_selection(model: &str, options: Value) -> Value {
    json!({"instanceId": CLAUDE_INSTANCE, "model": model, "options": options})
}

/// A launch that must be refused. A launch that went through instead is waited for, and its
/// stored effort, run and fake turn start are reported in the failure.
async fn refused_launch(s: &ClaudeStation, c: &mut Client<'_>, launch: Value) -> (String, String) {
    let reply = c
        .request(
            "tools/call",
            json!({"name": "conn_thread_launch", "arguments": launch}),
        )
        .await;
    if reply["result"]["isError"] == true {
        let failure: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        return (
            failure["code"].as_str().unwrap().to_owned(),
            failure["message"].as_str().unwrap().to_owned(),
        );
    }
    let launched = reply["result"]["structuredContent"].clone();
    if !launched["runId"].is_null() {
        settle(c, &launched).await;
    }
    let saved = projection_of(&s.0.f, launched["threadId"].as_str().unwrap()).await;
    panic!(
        "the launch {launch} was not refused: thread {} stored {}, run {} ran with {}, fake starts {:?}",
        launched["threadId"],
        saved["thread"]["modelSelection"],
        launched["runId"],
        saved["runs"][0]["modelSelection"],
        s.starts_of(&launched["runId"]),
    );
}

/// A Claude effort that the capped model no longer offers is refused before any thread, run
/// or turn exists, in each accepted option form, and the same request ID then launches the
/// corrected choice once.
#[tokio::test(flavor = "current_thread")]
async fn claude_launch_rejects_stale_effort() {
    let opus = "claude-opus-5-5";
    let s = claude_station(
        "claude-effort",
        vec![claude_model(opus, Some(&["low", "medium", "high"]), false)],
    );
    let mut c = Client::open(&s.0.f.service, client(true)).await;
    assert_eq!(
        s.advertised(&mut c, opus, "effort").await,
        vec![json!("low"), json!("medium"), json!("high")]
    );

    let before = s.work(&mut c, &[]).await;
    for (options, message) in [
        (json!({"effort": "xhigh"}), Some("hello")),
        (json!({" effort ": " xhigh "}), Some("hello")),
        (json!([{"id": "effort", "value": "xhigh"}]), Some("hello")),
        (
            json!([{"id": "effort", "value": "xhigh"}, {"id": "effort", "value": "high"}]),
            Some("hello"),
        ),
        // A fresh idle thread is refused too.
        (json!({"effort": "xhigh"}), None),
    ] {
        let (code, message) = refused_launch(
            &s,
            &mut c,
            claude_launch("stale-1", opus, options.clone(), message),
        )
        .await;
        assert_eq!(code, "invalid_request", "{options}: {message}");
        for word in [
            CLAUDE_INSTANCE,
            opus,
            "\"xhigh\"",
            "low, medium, high",
            "orchestrator_capabilities",
        ] {
            assert!(
                message.contains(word),
                "{options}: {word} missing: {message}"
            );
        }
        assert_eq!(s.work(&mut c, &[]).await, before, "{options} started work");
    }

    // The refusal did not take the request ID: the corrected request launches once.
    let corrected = claude_launch("stale-1", opus, json!({"effort": "high"}), Some("hello"));
    let launched = c.ok("conn_thread_launch", corrected.clone()).await;
    settle(&mut c, &launched).await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let high = claude_selection(opus, json!([{"id": "effort", "value": "high"}]));
    assert_eq!(launched["modelSelection"], high);
    let saved = projection_of(&s.0.f, &thread).await;
    assert_eq!(saved["thread"]["modelSelection"], high);
    assert_eq!(saved["runs"].as_array().unwrap().len(), 1);
    assert_eq!(saved["runs"][0]["id"], launched["runId"]);
    assert_eq!(saved["runs"][0]["modelSelection"], high);
    assert_eq!(s.starts_of(&launched["runId"]).len(), 1);
    let after = s.work(&mut c, &[&thread]).await;
    assert_eq!(
        after,
        Work {
            threads: before.threads + 1,
            runs: vec![1],
            sessions: before.sessions + 1,
            starts: before.starts + 1,
        }
    );
    // Its retry replays the run and starts nothing.
    let again = c.ok("conn_thread_launch", corrected).await;
    assert_eq!(
        (&again["threadId"], &again["runId"]),
        (&launched["threadId"], &launched["runId"])
    );
    assert_eq!(s.work(&mut c, &[&thread]).await, after);
}

/// Each accepted option form keeps its translation: a map's trimmed key and value, an array's
/// first effort entry, an exact custom model slug. What the gate does not check still launches
/// as before.
#[tokio::test(flavor = "current_thread")]
async fn claude_launch_checks_each_option_form_and_leaves_the_rest() {
    let opus = "claude-opus-5-5";
    let custom = "acme-opus-tuned";
    let s = claude_station(
        "claude-effort-forms",
        vec![
            claude_model(opus, Some(&["low", "medium", "high"]), false),
            claude_model(custom, Some(&["low", "high"]), false),
            claude_model("no-descriptors", None, false),
            claude_model("empty-choices", Some(&[]), false),
            json!({"slug": "wrong-type", "name": "wrong-type", "capabilities": {"optionDescriptors": [
                {"id": "effort", "label": "Effort", "type": "select", "options": {"low": true}}]}}),
            json!({"slug": "boolean-effort", "name": "boolean-effort", "capabilities": {"optionDescriptors": [
                {"id": "effort", "label": "Effort", "type": "boolean"}]}}),
        ],
    );
    let mut c = Client::open(&s.0.f.service, client(true)).await;
    assert_eq!(
        s.advertised(&mut c, custom, "effort").await,
        vec![json!("low"), json!("high")]
    );

    // Choice IDs that are not usable text break the listing's schema, so this model joins it
    // only after the listing was read.
    s.0.models.lock().unwrap().push(
        json!({"slug": "unusable-ids", "name": "unusable-ids", "capabilities": {"optionDescriptors": [
                {"id": "effort", "label": "Effort", "type": "select", "options": [{"id": 1}, {"id": " "}]}]}})
    );
    // The exact custom slug is checked against its own choices.
    let before = s.work(&mut c, &[]).await;
    let (code, message) = refused_launch(
        &s,
        &mut c,
        claude_launch(
            "form-custom",
            custom,
            json!({"effort": "medium"}),
            Some("hello"),
        ),
    )
    .await;
    assert_eq!(code, "invalid_request", "{message}");
    for word in [custom, "\"medium\"", "low, high"] {
        assert!(message.contains(word), "{word} missing: {message}");
    }
    assert_eq!(s.work(&mut c, &[]).await, before);

    for (key, model, options, stored) in [
        (
            "form-map",
            opus,
            json!({" effort ": " medium "}),
            json!([{"id": "effort", "value": "medium"}]),
        ),
        (
            "form-array",
            opus,
            json!([{"id": "effort", "value": "high"}, {"id": "effort", "value": "xhigh"}]),
            json!([{"id": "effort", "value": "high"}, {"id": "effort", "value": "xhigh"}]),
        ),
        (
            "form-custom",
            custom,
            json!({"effort": "high"}),
            json!([{"id": "effort", "value": "high"}]),
        ),
        // Omitted, blank and non-text efforts, and models without a usable effort list.
        ("omitted", opus, json!({}), json!([])),
        (
            "blank",
            opus,
            json!([{"id": "effort", "value": " "}]),
            json!([{"id": "effort", "value": " "}]),
        ),
        ("not-text", opus, json!({"effort": 3}), json!([])),
        (
            "unlisted",
            "Claude-Opus-5-5",
            json!({"effort": "xhigh"}),
            json!([{"id": "effort", "value": "xhigh"}]),
        ),
        (
            "no-descriptors",
            "no-descriptors",
            json!({"effort": "xhigh"}),
            json!([{"id": "effort", "value": "xhigh"}]),
        ),
        (
            "empty-choices",
            "empty-choices",
            json!({"effort": "xhigh"}),
            json!([{"id": "effort", "value": "xhigh"}]),
        ),
        (
            "wrong-type",
            "wrong-type",
            json!({"effort": "xhigh"}),
            json!([{"id": "effort", "value": "xhigh"}]),
        ),
        (
            "unusable-ids",
            "unusable-ids",
            json!({"effort": "xhigh"}),
            json!([{"id": "effort", "value": "xhigh"}]),
        ),
        (
            "boolean-effort",
            "boolean-effort",
            json!({"effort": "xhigh"}),
            json!([{"id": "effort", "value": "xhigh"}]),
        ),
    ] {
        let launched = c
            .ok(
                "conn_thread_launch",
                claude_launch(key, model, options, Some("hello")),
            )
            .await;
        settle(&mut c, &launched).await;
        let saved = projection_of(&s.0.f, launched["threadId"].as_str().unwrap()).await;
        assert_eq!(
            saved["runs"][0]["modelSelection"],
            claude_selection(model, stored),
            "{key}"
        );
        assert_eq!(s.starts_of(&launched["runId"]).len(), 1, "{key}");
    }
}

/// An advertised effort outside the standard levels launches as given: the thread and its
/// first run keep it unchanged.
#[tokio::test(flavor = "current_thread")]
async fn claude_launch_keeps_an_advertised_nonstandard_effort() {
    let custom = "acme-opus-tuned";
    let s = claude_station(
        "claude-effort-custom-choice",
        vec![claude_model(
            custom,
            Some(&["low", "medium", "high", "research-focus"]),
            false,
        )],
    );
    let mut c = Client::open(&s.0.f.service, client(true)).await;
    assert!(
        s.advertised(&mut c, custom, "effort")
            .await
            .contains(&json!("research-focus"))
    );
    let before = s.work(&mut c, &[]).await;
    let launched = c
        .ok(
            "conn_thread_launch",
            claude_launch(
                "research",
                custom,
                json!({"effort": "research-focus"}),
                Some("hello"),
            ),
        )
        .await;
    settle(&mut c, &launched).await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let research = claude_selection(custom, json!([{"id": "effort", "value": "research-focus"}]));
    let saved = projection_of(&s.0.f, &thread).await;
    assert_eq!(saved["thread"]["modelSelection"], research);
    assert_eq!(saved["runs"].as_array().unwrap().len(), 1);
    assert_eq!(saved["runs"][0]["id"], launched["runId"]);
    assert_eq!(saved["runs"][0]["modelSelection"], research);
    assert_eq!(s.starts_of(&launched["runId"]).len(), 1);
    assert_eq!(
        s.work(&mut c, &[&thread]).await,
        Work {
            threads: before.threads + 1,
            runs: vec![1],
            sessions: before.sessions + 1,
            starts: before.starts + 1,
        }
    );
}

/// What was accepted or refused while the model offered xhigh replays unchanged after a cap
/// drops it. New work with xhigh, a fresh launch or an idle launch's first message, is refused.
#[tokio::test(flavor = "current_thread")]
async fn accepted_claude_effort_replays_after_a_cap() {
    let opus = "claude-opus-5-5";
    let full = ["low", "medium", "high", "xhigh", "max"];
    let s = claude_station(
        "claude-effort-cap",
        vec![claude_model(opus, Some(&full), false)],
    );
    let mut c = Client::open(&s.0.f.service, client(true)).await;
    let xhigh = json!({"effort": "xhigh"});
    let xhigh_options = json!([{"id": "effort", "value": "xhigh"}]);

    let first = claude_launch("cap-run", opus, xhigh.clone(), Some("hello"));
    let launched = c.ok("conn_thread_launch", first.clone()).await;
    settle(&mut c, &launched).await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    // An idle launch with no first message yet.
    let idle = claude_launch("cap-idle", opus, xhigh.clone(), None);
    let idle_launched = c.ok("conn_thread_launch", idle.clone()).await;
    assert!(idle_launched["runId"].is_null(), "{idle_launched}");
    let idle_thread = idle_launched["threadId"].as_str().unwrap().to_owned();
    // The engine refuses an idle Claude thread's `/goal pause`, and a new thread's, and
    // records it.
    let goal = claude_launch("cap-goal", opus, xhigh.clone(), None);
    let goal_thread = c.ok("conn_thread_launch", goal).await["threadId"]
        .as_str()
        .unwrap()
        .to_owned();
    let goal_pause = claude_launch("cap-goal", opus, xhigh.clone(), Some("/goal pause"));
    let (code, recorded) = c.failure("conn_thread_launch", goal_pause.clone()).await;
    assert_eq!(code, "invalid_request", "{recorded}");
    assert!(recorded.contains("cannot be paused"), "{recorded}");
    let fresh_pause = claude_launch("cap-goal-new", opus, xhigh.clone(), Some("/goal pause"));
    let (code, fresh_recorded) = c.failure("conn_thread_launch", fresh_pause.clone()).await;
    assert_eq!(code, "invalid_request", "{fresh_recorded}");
    assert!(
        fresh_recorded.contains("cannot be paused"),
        "{fresh_recorded}"
    );

    s.0.models.lock().unwrap()[0] = claude_model(opus, Some(&["low", "medium", "high"]), false);
    assert_eq!(
        s.advertised(&mut c, opus, "effort").await,
        vec![json!("low"), json!("medium"), json!("high")]
    );
    let threads = [thread.as_str(), idle_thread.as_str(), goal_thread.as_str()];
    let before = s.work(&mut c, &threads).await;
    assert_eq!(before.runs, vec![1, 0, 0]);
    let idle_saved = projection_of(&s.0.f, &idle_thread).await;

    // The accepted launch replays its thread, run and run selection.
    let replay = c.ok("conn_thread_launch", first).await;
    assert_eq!(
        (&replay["threadId"], &replay["runId"]),
        (&launched["threadId"], &launched["runId"])
    );
    let saved = projection_of(&s.0.f, &thread).await;
    assert_eq!(saved["runs"][0]["id"], launched["runId"]);
    assert_eq!(
        saved["runs"][0]["modelSelection"],
        claude_selection(opus, xhigh_options.clone())
    );
    assert_eq!(s.work(&mut c, &threads).await, before);

    // A fresh launch and a fresh idle thread with xhigh are refused.
    for message in [Some("hello"), None] {
        let (code, message) = refused_launch(
            &s,
            &mut c,
            claude_launch("cap-new", opus, xhigh.clone(), message),
        )
        .await;
        assert_eq!(code, "invalid_request", "{message}");
        assert!(message.contains("\"xhigh\""), "{message}");
        assert_eq!(s.work(&mut c, &threads).await, before);
    }

    // The recorded refusals replay with their own reason, not an effort error.
    for (launch, reason) in [(goal_pause, &recorded), (fresh_pause, &fresh_recorded)] {
        let (code, message) = c.failure("conn_thread_launch", launch).await;
        assert_eq!(code, "invalid_request", "{message}");
        assert!(
            message.ends_with(&format!("previously rejected: {reason}")),
            "{message}"
        );
        assert!(!message.contains("does not support"), "{message}");
        assert_eq!(s.work(&mut c, &threads).await, before);
    }

    // The idle launch replays without a message, unchecked.
    let idle_replay = c.ok("conn_thread_launch", idle).await;
    assert_eq!(idle_replay["threadId"], idle_launched["threadId"]);
    assert!(idle_replay["runId"].is_null(), "{idle_replay}");
    assert_eq!(s.work(&mut c, &threads).await, before);

    // Its first message would start a run: xhigh is refused and the idle thread stays as it was.
    let (code, message) = refused_launch(
        &s,
        &mut c,
        claude_launch("cap-idle", opus, xhigh.clone(), Some("hello")),
    )
    .await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(message.contains("\"xhigh\""), "{message}");
    assert_eq!(s.work(&mut c, &threads).await, before);
    assert_eq!(projection_of(&s.0.f, &idle_thread).await, idle_saved);

    // The same ID corrected to high starts its one run.
    let corrected = c
        .ok(
            "conn_thread_launch",
            claude_launch("cap-idle", opus, json!({"effort": "high"}), Some("hello")),
        )
        .await;
    settle(&mut c, &corrected).await;
    assert_eq!(corrected["threadId"], idle_launched["threadId"]);
    let idle_after = projection_of(&s.0.f, &idle_thread).await;
    assert_eq!(idle_after["runs"].as_array().unwrap().len(), 1);
    assert_eq!(idle_after["runs"][0]["id"], corrected["runId"]);
    assert_eq!(
        idle_after["runs"][0]["modelSelection"],
        claude_selection(opus, json!([{"id": "effort", "value": "high"}]))
    );
    assert_eq!(s.starts_of(&corrected["runId"]).len(), 1);
    assert_eq!(
        s.work(&mut c, &threads).await,
        Work {
            threads: before.threads,
            runs: vec![1, 1, 0],
            sessions: before.sessions + 1,
            starts: before.starts + 1,
        }
    );
}

/// Ultrathink and the boolean Ultracode option pass where advertised, and the legacy
/// `ultracode` effort where the model has the toggle. Without the toggle that legacy effort
/// is refused, and the toggle never admits an effort the model does not offer.
#[tokio::test(flavor = "current_thread")]
async fn claude_launch_keeps_special_effort_controls() {
    let ultra = "opus-ultra";
    let capped = "opus-capped";
    let s = claude_station(
        "claude-effort-special",
        vec![
            claude_model(
                ultra,
                Some(&["low", "medium", "high", "xhigh", "ultrathink"]),
                true,
            ),
            claude_model(capped, Some(&["low", "medium", "high"]), false),
        ],
    );
    let mut c = Client::open(&s.0.f.service, client(true)).await;
    assert_eq!(
        s.advertised(&mut c, ultra, "ultracode").await,
        vec![json!(false), json!(true)]
    );

    for (key, options, stored) in [
        (
            "ultrathink",
            json!({"effort": "ultrathink"}),
            json!([{"id": "effort", "value": "ultrathink"}]),
        ),
        (
            "toggle",
            json!([{"id": "effort", "value": "xhigh"}, {"id": "ultracode", "value": true}]),
            json!([{"id": "effort", "value": "xhigh"}, {"id": "ultracode", "value": true}]),
        ),
        (
            "legacy",
            json!({"effort": "ultracode"}),
            json!([{"id": "effort", "value": "ultracode"}]),
        ),
    ] {
        let launched = c
            .ok(
                "conn_thread_launch",
                claude_launch(key, ultra, options, Some("hello")),
            )
            .await;
        settle(&mut c, &launched).await;
        let saved = projection_of(&s.0.f, launched["threadId"].as_str().unwrap()).await;
        assert_eq!(
            saved["runs"][0]["modelSelection"],
            claude_selection(ultra, stored),
            "{key}"
        );
        assert_eq!(s.starts_of(&launched["runId"]).len(), 1, "{key}");
    }

    let before = s.work(&mut c, &[]).await;
    for (model, options, refused) in [
        (
            ultra,
            json!([{"id": "effort", "value": "max"}, {"id": "ultracode", "value": true}]),
            "max",
        ),
        (capped, json!({"effort": "ultracode"}), "ultracode"),
        (capped, json!({"effort": "ultrathink"}), "ultrathink"),
    ] {
        let (code, message) = refused_launch(
            &s,
            &mut c,
            claude_launch("special-refused", model, options.clone(), Some("hello")),
        )
        .await;
        assert_eq!(code, "invalid_request", "{options}: {message}");
        assert!(
            message.contains(&format!("\"{refused}\"")),
            "{options}: {message}"
        );
        assert_eq!(s.work(&mut c, &[]).await, before, "{options} started work");
    }
}

/// The Sonnet model the upgrade tests offer, and the Opus model they list only as needing a
/// newer Claude Code.
const SONNET: &str = "claude-sonnet-4-6";
const OPUS: &str = "claude-opus-5-5";

/// A Claude launch with no `options` field.
fn claude_plain(key: &str, model: &str, message: Option<&str>) -> Value {
    let mut launch = claude_launch(key, model, json!(null), message);
    launch["modelSelection"]
        .as_object_mut()
        .unwrap()
        .remove("options");
    launch
}

/// The full entry of an instance on Claude Code `version` that lists each `(slug, minVersion)`
/// under `updateRequiredModels`.
fn update_required(version: &str, required: &[(&str, Value)]) -> Value {
    let required: Vec<Value> = required
        .iter()
        .map(|(slug, min)| {
            let mut entry = json!({"slug": slug, "name": slug});
            if !min.is_null() {
                entry["minVersion"] = min.clone();
            }
            entry
        })
        .collect();
    json!({"version": version, "updateRequiredModels": required})
}

/// The model ids `orchestrator_capabilities` offers on [`CLAUDE_INSTANCE`].
async fn offered_models(c: &mut Client<'_>) -> Vec<Value> {
    let listed = c.ok("orchestrator_capabilities", json!({})).await;
    listed["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["providerInstanceId"] == CLAUDE_INSTANCE)
        .and_then(|p| p["models"].as_array())
        .into_iter()
        .flatten()
        .map(|m| m["id"].clone())
        .collect()
}

/// Asserts the upgrade refusal names what the caller needs to recover.
fn assert_upgrade_refusal(code: &str, message: &str, model: &str, installed: Option<&str>) {
    assert_eq!(code, "invalid_request", "{message}");
    for word in [
        CLAUDE_INSTANCE,
        model,
        "requires Claude Code 2.1.280 or newer",
        "Update Claude Code",
        "refresh its provider status",
        "orchestrator_capabilities",
        "same clientRequestId",
    ] {
        assert!(message.contains(word), "{word} missing: {message}");
    }
    match installed {
        Some(version) => assert!(
            message.contains(&format!("reports Claude Code {version}")),
            "{message}"
        ),
        None => assert!(!message.contains("reports"), "{message}"),
    }
    assert!(!message.contains("does not support"), "{message}");
}

/// A model the instance lists only as needing a newer Claude Code is refused before any
/// thread, run, session, turn or worktree exists, with or without an effort. The same request
/// ID then launches an available model once, and after the upgrade a refused ID launches Opus.
#[tokio::test(flavor = "current_thread")]
async fn claude_launch_rejects_update_required_model() {
    let s = claude_station(
        "claude-update-required",
        vec![claude_model(
            SONNET,
            Some(&["low", "medium", "high"]),
            false,
        )],
    );
    s.set_entry(update_required("2.1.200", &[(OPUS, json!("2.1.280"))]));
    let mut c = Client::open(&s.0.f.service, client(true)).await;
    assert_eq!(offered_models(&mut c).await, vec![json!(SONNET)]);

    let before = s.work(&mut c, &[]).await;
    let stale = claude_plain("upgrade-1", OPUS, Some("hello"));
    for _ in 0..2 {
        let (code, message) = refused_launch(&s, &mut c, stale.clone()).await;
        assert_upgrade_refusal(&code, &message, OPUS, Some("2.1.200"));
        assert_eq!(
            s.work(&mut c, &[]).await,
            before,
            "the refusal started work"
        );
    }
    let mut worktree = claude_plain("upgrade-2", OPUS, Some("hello"));
    worktree["workspaceStrategy"] =
        json!({"type": "worktree", "baseRef": "main", "branch": "feature/opus"});
    for launch in [
        // A fresh idle thread.
        claude_plain("upgrade-2", OPUS, None),
        // An explicit effort.
        claude_launch("upgrade-2", OPUS, json!({"effort": "high"}), Some("hello")),
        // A new worktree.
        worktree,
    ] {
        let (code, message) = refused_launch(&s, &mut c, launch.clone()).await;
        assert_upgrade_refusal(&code, &message, OPUS, Some("2.1.200"));
        assert_eq!(s.work(&mut c, &[]).await, before, "{launch} started work");
    }
    assert_eq!(s.provisioned(), 0);

    // The refusal did not take the request ID: the same ID corrected to Sonnet launches once.
    let corrected = claude_plain("upgrade-1", SONNET, Some("hello"));
    let launched = c.ok("conn_thread_launch", corrected.clone()).await;
    settle(&mut c, &launched).await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    assert_eq!(launched["modelSelection"]["model"], SONNET, "{launched}");
    let saved = projection_of(&s.0.f, &thread).await;
    assert_eq!(
        saved["thread"]["modelSelection"],
        launched["modelSelection"]
    );
    assert_eq!(saved["runs"].as_array().unwrap().len(), 1);
    assert_eq!(saved["runs"][0]["id"], launched["runId"]);
    assert_eq!(saved["runs"][0]["modelSelection"]["model"], SONNET);
    assert_eq!(s.starts_of(&launched["runId"]).len(), 1);
    let after = s.work(&mut c, &[&thread]).await;
    assert_eq!(
        after,
        Work {
            threads: before.threads + 1,
            runs: vec![1],
            sessions: before.sessions + 1,
            starts: before.starts + 1,
        }
    );
    let again = c.ok("conn_thread_launch", corrected).await;
    assert_eq!(
        (&again["threadId"], &again["runId"]),
        (&launched["threadId"], &launched["runId"])
    );
    assert_eq!(s.work(&mut c, &[&thread]).await, after);

    // After an upgrade the instance lists Opus: a request ID refused before launches it once.
    s.0.models
        .lock()
        .unwrap()
        .push(claude_model(OPUS, Some(&["low", "medium", "high"]), false));
    s.set_entry(json!({"version": "2.1.280"}));
    let retry = claude_plain("upgrade-2", OPUS, Some("hello"));
    let upgraded = c.ok("conn_thread_launch", retry.clone()).await;
    settle(&mut c, &upgraded).await;
    let opus_thread = upgraded["threadId"].as_str().unwrap().to_owned();
    assert_eq!(upgraded["modelSelection"]["model"], OPUS, "{upgraded}");
    assert_eq!(s.starts_of(&upgraded["runId"]).len(), 1);
    let upgraded_work = s.work(&mut c, &[&thread, &opus_thread]).await;
    assert_eq!(
        upgraded_work,
        Work {
            threads: before.threads + 2,
            runs: vec![1, 1],
            sessions: before.sessions + 2,
            starts: before.starts + 2,
        }
    );
    let replay = c.ok("conn_thread_launch", retry).await;
    assert_eq!(
        (&replay["threadId"], &replay["runId"]),
        (&upgraded["threadId"], &upgraded["runId"])
    );
    assert_eq!(
        s.work(&mut c, &[&thread, &opus_thread]).await,
        upgraded_work
    );
    assert_eq!(s.provisioned(), 0);
}

/// Only explicit evidence refuses: an exact available model, a custom overlay among them,
/// wins and keeps its effort check; agreeing duplicate minimums refuse; bad or conflicting
/// minimums, another instance's or driver's evidence, an unknown slug and an alias launch as
/// before.
#[tokio::test(flavor = "current_thread")]
async fn claude_launch_update_evidence_rules() {
    let custom = "acme-opus-tuned";
    let s = claude_station(
        "claude-update-evidence",
        vec![
            claude_model(SONNET, Some(&["low", "medium", "high"]), false),
            claude_model(custom, Some(&["low", "high"]), false),
        ],
    );
    let mut c = Client::open(&s.0.f.service, client(true)).await;

    // An available custom overlay wins over upgrade evidence for its slug.
    s.set_entry(update_required("2.1.200", &[(custom, json!("2.1.280"))]));
    for (key, options) in [
        ("custom-plain", json!(null)),
        ("custom-high", json!({"effort": "high"})),
    ] {
        let mut launch = claude_launch(key, custom, options, Some("hello"));
        if launch["modelSelection"]["options"].is_null() {
            launch["modelSelection"]
                .as_object_mut()
                .unwrap()
                .remove("options");
        }
        let launched = c.ok("conn_thread_launch", launch).await;
        settle(&mut c, &launched).await;
        assert_eq!(s.starts_of(&launched["runId"]).len(), 1, "{key}");
    }
    let before = s.work(&mut c, &[]).await;
    let (code, message) = refused_launch(
        &s,
        &mut c,
        claude_launch(
            "custom-max",
            custom,
            json!({"effort": "max"}),
            Some("hello"),
        ),
    )
    .await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(
        message.contains("does not support effort \"max\""),
        "{message}"
    );
    assert!(!message.contains("requires Claude Code"), "{message}");
    assert_eq!(s.work(&mut c, &[]).await, before);

    // Agreeing duplicate minimums, trimmed, refuse; with no version reported, none is named.
    for (entry, installed) in [
        (
            update_required(
                "2.1.200",
                &[(OPUS, json!("2.1.280")), (OPUS, json!(" 2.1.280 "))],
            ),
            Some("2.1.200"),
        ),
        (
            json!({"updateRequiredModels": [{"slug": OPUS, "minVersion": "2.1.280"}]}),
            None,
        ),
    ] {
        s.set_entry(entry.clone());
        let (code, message) =
            refused_launch(&s, &mut c, claude_plain("dup", OPUS, Some("hello"))).await;
        assert_upgrade_refusal(&code, &message, OPUS, installed);
        assert_eq!(s.work(&mut c, &[]).await, before, "{entry} started work");
    }

    // Anything short of explicit, agreeing evidence for this exact instance and slug launches.
    let opus_evidence = update_required("2.1.200", &[(OPUS, json!("2.1.280"))]);
    let mut other_driver = opus_evidence.clone();
    other_driver["driver"] = json!("opencode");
    let mut other_instance = listing("claude-spare", "claudeAgent", "authenticated", json!([]));
    other_instance["updateRequiredModels"] = opus_evidence["updateRequiredModels"].clone();
    let cases = [
        (
            "blank",
            update_required("2.1.200", &[(OPUS, json!("  "))]),
            OPUS,
        ),
        (
            "number",
            update_required("2.1.200", &[(OPUS, json!(2.1))]),
            OPUS,
        ),
        (
            "missing",
            update_required("2.1.200", &[(OPUS, json!(null))]),
            OPUS,
        ),
        (
            "partly-blank",
            update_required("2.1.200", &[(OPUS, json!("2.1.280")), (OPUS, json!(""))]),
            OPUS,
        ),
        (
            "conflicting",
            update_required(
                "2.1.200",
                &[(OPUS, json!("2.1.280")), (OPUS, json!("2.1.300"))],
            ),
            OPUS,
        ),
        (
            "not-a-list",
            json!({"version": "2.1.200", "updateRequiredModels": {"slug": OPUS, "minVersion": "2.1.280"}}),
            OPUS,
        ),
        (
            "other-instance",
            json!({"version": "2.1.200", "others": [other_instance]}),
            OPUS,
        ),
        ("other-driver", other_driver, OPUS),
        ("unknown", opus_evidence.clone(), "claude-mystery-1"),
        ("alias", opus_evidence.clone(), "opus-5.5"),
    ];
    // A bare family is reserved. It cannot fall through as a CLI alias
    // when the instance has no eligible local release.
    s.set_entry(opus_evidence);
    let (code, _) = refused_launch(&s, &mut c, claude_plain("family", "opus", Some("hello"))).await;
    assert_eq!(code, "model_unavailable");
    assert_eq!(s.work(&mut c, &[]).await, before);
    for (key, entry, model) in cases {
        s.set_entry(entry);
        let launched = c
            .ok(
                "conn_thread_launch",
                claude_plain(key, model, Some("hello")),
            )
            .await;
        settle(&mut c, &launched).await;
        assert_eq!(launched["modelSelection"]["model"], model, "{key}");
        assert_eq!(s.starts_of(&launched["runId"]).len(), 1, "{key}");
    }
}

/// What was accepted or refused while Opus was available replays unchanged after the instance
/// lists it as needing a newer Claude Code. An idle launch's first message with Opus is new
/// work and is refused; the same ID corrected to Sonnet starts one run.
#[tokio::test(flavor = "current_thread")]
async fn accepted_claude_launch_replays_after_update_required() {
    let s = claude_station(
        "claude-update-replay",
        vec![
            claude_model(OPUS, Some(&["low", "medium", "high"]), false),
            claude_model(SONNET, Some(&["low", "medium", "high"]), false),
        ],
    );
    let mut c = Client::open(&s.0.f.service, client(true)).await;

    let first = claude_plain("dg-run", OPUS, Some("hello"));
    let launched = c.ok("conn_thread_launch", first.clone()).await;
    settle(&mut c, &launched).await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let idle = claude_plain("dg-idle", OPUS, None);
    let idle_launched = c.ok("conn_thread_launch", idle.clone()).await;
    assert!(idle_launched["runId"].is_null(), "{idle_launched}");
    let idle_thread = idle_launched["threadId"].as_str().unwrap().to_owned();
    // The engine refuses an idle Claude thread's `/goal pause` and records it.
    let goal_thread = c
        .ok("conn_thread_launch", claude_plain("dg-goal", OPUS, None))
        .await["threadId"]
        .as_str()
        .unwrap()
        .to_owned();
    let goal_pause = claude_plain("dg-goal", OPUS, Some("/goal pause"));
    let (code, recorded) = c.failure("conn_thread_launch", goal_pause.clone()).await;
    assert_eq!(code, "invalid_request", "{recorded}");
    assert!(recorded.contains("cannot be paused"), "{recorded}");

    // Discovery now lists Opus only as needing Claude Code 2.1.280.
    s.0.models.lock().unwrap().remove(0);
    s.set_entry(update_required("2.1.200", &[(OPUS, json!("2.1.280"))]));
    assert_eq!(offered_models(&mut c).await, vec![json!(SONNET)]);
    let threads = [thread.as_str(), idle_thread.as_str(), goal_thread.as_str()];
    let before = s.work(&mut c, &threads).await;
    assert_eq!(before.runs, vec![1, 0, 0]);
    let idle_saved = projection_of(&s.0.f, &idle_thread).await;

    // The accepted launch replays its thread, run and run selection.
    let replay = c.ok("conn_thread_launch", first).await;
    assert_eq!(
        (&replay["threadId"], &replay["runId"]),
        (&launched["threadId"], &launched["runId"])
    );
    let saved = projection_of(&s.0.f, &thread).await;
    assert_eq!(saved["runs"][0]["id"], launched["runId"]);
    assert_eq!(saved["runs"][0]["modelSelection"]["model"], OPUS);
    assert_eq!(s.work(&mut c, &threads).await, before);

    // The recorded refusal replays with its own reason.
    let (code, message) = c.failure("conn_thread_launch", goal_pause).await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(
        message.ends_with(&format!("previously rejected: {recorded}")),
        "{message}"
    );
    assert!(!message.contains("requires Claude Code"), "{message}");
    assert_eq!(s.work(&mut c, &threads).await, before);

    // The idle launch replays without a message, unchecked.
    let idle_replay = c.ok("conn_thread_launch", idle).await;
    assert_eq!(idle_replay["threadId"], idle_launched["threadId"]);
    assert!(idle_replay["runId"].is_null(), "{idle_replay}");
    assert_eq!(s.work(&mut c, &threads).await, before);

    // Its first message with Opus would start a run: it is refused and the thread is kept.
    let (code, message) =
        refused_launch(&s, &mut c, claude_plain("dg-idle", OPUS, Some("hello"))).await;
    assert_upgrade_refusal(&code, &message, OPUS, Some("2.1.200"));
    assert_eq!(s.work(&mut c, &threads).await, before);
    assert_eq!(projection_of(&s.0.f, &idle_thread).await, idle_saved);

    // The same ID corrected to Sonnet starts its one run.
    let corrected = c
        .ok(
            "conn_thread_launch",
            claude_plain("dg-idle", SONNET, Some("hello")),
        )
        .await;
    settle(&mut c, &corrected).await;
    assert_eq!(corrected["threadId"], idle_launched["threadId"]);
    let idle_after = projection_of(&s.0.f, &idle_thread).await;
    assert_eq!(idle_after["runs"].as_array().unwrap().len(), 1);
    assert_eq!(idle_after["runs"][0]["id"], corrected["runId"]);
    assert_eq!(idle_after["runs"][0]["modelSelection"]["model"], SONNET);
    assert_eq!(s.starts_of(&corrected["runId"]).len(), 1);
    assert_eq!(
        s.work(&mut c, &threads).await,
        Work {
            threads: before.threads,
            runs: vec![1, 1, 0],
            sessions: before.sessions + 1,
            starts: before.starts + 1,
        }
    );
}

/// A synthetic private marker in the model slug and the prompt: neither may reach
/// `task_refusal`.
const PRIVATE_MARKER: &str = "private-marker-7f3a9c";

/// A call's MCP reply: its serialized failure object when it failed, else its success.
async fn reply_of(c: &mut Client<'_>, tool: &str, args: Value) -> Result<Value, Value> {
    let reply = c
        .request("tools/call", json!({"name": tool, "arguments": args}))
        .await;
    let result = &reply["result"];
    if result["isError"] == true {
        Err(serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap())
    } else {
        Ok(result["structuredContent"].clone())
    }
}

/// Asserts a refused launch's legacy `code` and `message` and its `task_refusal`: one of the
/// two codes, with a single printable line of at most 512 bytes that names no private input.
fn assert_task_refusal(failure: &Value, expected: &str) {
    assert_eq!(failure["_tag"], "OrchestratorMcpFailure", "{failure}");
    assert_eq!(failure["code"], "invalid_request", "{failure}");
    assert!(
        failure["message"].as_str().is_some_and(|m| !m.is_empty()),
        "{failure}"
    );
    let refusal = &failure["task_refusal"];
    assert!(refusal.is_object(), "task_refusal missing: {failure}");
    assert_eq!(refusal["code"], expected, "{failure}");
    assert_eq!(refusal.as_object().unwrap().len(), 2, "{refusal}");
    let text = refusal["message"].as_str().unwrap_or_default();
    assert!(!text.trim().is_empty() && text.len() <= 512, "{refusal}");
    assert!(!text.chars().any(char::is_control), "{refusal}");
    let serialized = refusal.to_string().to_lowercase();
    for private in [
        PRIVATE_MARKER,
        "xhigh",
        "2.1.280",
        "2.1.200",
        CLAUDE_INSTANCE,
        "research-west",
    ] {
        assert!(!serialized.contains(private), "{private} leaked: {refusal}");
    }
}

/// A Station whose Claude instance offers Sonnet, and a private-marker model at low and medium,
/// and lists Opus only as needing Claude Code 2.1.280.
fn refusal_station(name: &str) -> (ClaudeStation, String) {
    let private_model = format!("claude-{PRIVATE_MARKER}");
    let s = claude_station(
        name,
        vec![
            claude_model(SONNET, Some(&["low", "medium", "high"]), false),
            claude_model(&private_model, Some(&["low", "medium"]), false),
        ],
    );
    s.set_entry(update_required("2.1.200", &[(OPUS, json!("2.1.280"))]));
    (s, private_model)
}

/// A Claude launch of a model the instance cannot run carries `model_refused` beside the
/// legacy refusal, with and without a prompt, and makes no thread, run, session or turn.
#[tokio::test(flavor = "current_thread")]
async fn task_safe_refusal_marks_claude_launch_model() {
    let (s, _) = refusal_station("task-refusal-launch-model");
    let mut c = Client::open(&s.0.f.service, client(true)).await;
    let before = s.work(&mut c, &[]).await;
    let prompt = format!("secret prompt {PRIVATE_MARKER}");
    for (key, message) in [("model-1", Some(prompt.as_str())), ("model-2", None)] {
        let failure = reply_of(
            &mut c,
            "conn_thread_launch",
            claude_plain(key, OPUS, message),
        )
        .await
        .expect_err("the launch was accepted");
        assert_task_refusal(&failure, "model_refused");
        assert_upgrade_refusal(
            failure["code"].as_str().unwrap(),
            failure["message"].as_str().unwrap(),
            OPUS,
            Some("2.1.200"),
        );
        assert_eq!(s.work(&mut c, &[]).await, before, "{key} started work");
    }
}

/// A Claude launch at an effort the model does not offer carries `effort_refused`; the legacy
/// message still names the model, the marker never reaches `task_refusal`, nothing starts, and
/// the corrected launch under the same request ID succeeds unmarked.
#[tokio::test(flavor = "current_thread")]
async fn task_safe_refusal_marks_claude_launch_effort() {
    let (s, private_model) = refusal_station("task-refusal-launch-effort");
    let mut c = Client::open(&s.0.f.service, client(true)).await;
    let before = s.work(&mut c, &[]).await;
    let prompt = format!("secret prompt {PRIVATE_MARKER}");
    let failure = reply_of(
        &mut c,
        "conn_thread_launch",
        claude_launch(
            "effort-1",
            &private_model,
            json!({"effort": "xhigh"}),
            Some(&prompt),
        ),
    )
    .await
    .expect_err("the launch was accepted");
    assert_task_refusal(&failure, "effort_refused");
    assert!(
        failure["message"]
            .as_str()
            .unwrap()
            .contains(&private_model),
        "{failure}"
    );
    assert_eq!(s.work(&mut c, &[]).await, before);

    let launched = reply_of(
        &mut c,
        "conn_thread_launch",
        claude_launch(
            "effort-1",
            &private_model,
            json!({"effort": "low"}),
            Some("hello"),
        ),
    )
    .await
    .expect("the corrected launch");
    assert!(launched.get("task_refusal").is_none(), "{launched}");
    settle(&mut c, &launched).await;
}

/// An accepted launch and unrelated launch failures carry no `task_refusal`.
#[tokio::test(flavor = "current_thread")]
async fn task_safe_refusal_leaves_other_launches_unmarked() {
    let (s, _) = refusal_station("task-refusal-launch-other");
    let mut c = Client::open(&s.0.f.service, client(true)).await;
    let launched = reply_of(
        &mut c,
        "conn_thread_launch",
        claude_plain("plain-1", SONNET, Some("hello")),
    )
    .await
    .expect("an available model launches");
    assert!(launched.get("task_refusal").is_none(), "{launched}");
    settle(&mut c, &launched).await;

    let mut bad_path = claude_plain("unrelated-1", SONNET, Some("hello"));
    bad_path["workspaceStrategy"] =
        json!({"type": "existing_worktree", "worktreePath": "/nonexistent/private"});
    let mut unknown = claude_plain("unrelated-2", SONNET, Some("hello"));
    unknown["projectId"] = json!("no-such-project");
    for args in [bad_path, unknown] {
        let failure = reply_of(&mut c, "conn_thread_launch", args.clone())
            .await
            .expect_err("the launch was accepted");
        assert!(failure.get("task_refusal").is_none(), "{args}: {failure}");
    }
}

/// A Codex launch refused for its effort carries `effort_refused` and starts nothing.
#[tokio::test(flavor = "current_thread")]
async fn task_safe_refusal_marks_codex_launch_effort() {
    let s = codex_station(
        "task-refusal-codex-launch",
        vec![codex_model("private-model", Some(&["low", "medium"]))],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let before = s.work(&mut c, &[]).await;
    let failure = reply_of(
        &mut c,
        "conn_thread_launch",
        codex_launch(
            "codex-1",
            "private-model",
            json!({"reasoningEffort": "xhigh"}),
        ),
    )
    .await
    .expect_err("the launch was accepted");
    assert_task_refusal(&failure, "effort_refused");
    assert!(
        !failure["task_refusal"]
            .to_string()
            .contains("private-model")
    );
    assert_eq!(s.work(&mut c, &[]).await, before);
}
