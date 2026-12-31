use super::*;
use conn_provider::{ProviderError, ResumeThreadInput};

fn all_frames(fixture: &Fixture) -> Vec<Value> {
    std::fs::read_to_string(fixture.dir.join("codex.stdin"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn app_server_receives_the_declared_client_and_capabilities_before_thread_setup() {
    let f = Fixture::open("handshake", &script("null", &[]), Duration::from_secs(1)).await;
    let frames = all_frames(&f);
    f.finish().await;
    assert_eq!(frames[0]["method"], "initialize");
    assert_eq!(
        frames[0]["params"],
        json!({
            "clientInfo": {
                "name": "Conn",
                "title": "Conn",
                "version": crate::launch::CLIENT_VERSION,
            },
            "capabilities": {
                "experimentalApi": true,
                "optOutNotificationMethods": ["turn/diff/updated"],
                "extensions": {
                    "io.modelcontextprotocol/ui": {"mimeTypes": ["text/html;profile=mcp-app"]}
                },
            },
        })
    );
    assert_eq!(frames[1]["method"], "initialized");
}

#[tokio::test]
async fn workspace_mcp_and_delegated_start_receive_their_own_thread_identity() {
    let cases = r#"    *'"method":"config/read"'*) emit "{\"id\":$id,\"result\":{\"config\":{\"mcp_servers\":{\"local\":{\"command\":\"tool\"},\"web\":{\"url\":\"http://localhost\"},\"ignored.name\":{\"command\":\"tool\"}}}}}" ;;"#;
    let f = Fixture::open(
        "workspace-mcp",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    let other = f.second_session().await;
    other
        .ensure_thread(EnsureThreadInput {
            thread_id: "thread:delegated-task:abc".into(),
            title: None,
            model_selection: selection(),
            runtime_policy: policy(),
            existing_provider_thread: None,
        })
        .await
        .unwrap();
    let frames = all_frames(&f);
    let starts: Vec<_> = frames
        .iter()
        .filter(|v| v["method"] == "thread/start")
        .collect();
    for (start, id) in starts.iter().zip(["t1", "thread:delegated-task:abc"]) {
        let config = &start["params"]["config"];
        assert_eq!(config["mcp_servers.local.env.CONN_THREAD_ID"], id);
        assert!(config.get("mcp_servers.web.env.CONN_THREAD_ID").is_none());
        assert!(
            config
                .get("mcp_servers.ignored.name.env.CONN_THREAD_ID")
                .is_none()
        );
    }
    assert_eq!(starts[0]["params"]["threadSource"], "user");
    assert_eq!(starts[1]["params"]["threadSource"], "subagent");
    other.close().await;
    f.finish().await;
}

#[tokio::test]
async fn explicit_compaction_restores_context_after_completion_with_its_original_role() {
    let cases = r#"    *'"method":"thread/compact/start"'*)
      emit "{\"id\":$id,\"result\":{}}"
      emit '{"method":"turn/started","params":{"threadId":"th1","turn":{"id":"compact"}}}'
      emit '{"method":"item/completed","params":{"threadId":"th1","turnId":"compact","item":{"id":"cc","type":"contextCompaction"}}}'
      emit '{"method":"turn/completed","params":{"threadId":"th1","turn":{"id":"compact","status":"completed"}}}' ;;
    *'"method":"thread/inject_items"'*) emit "{\"id\":$id,\"result\":{}}" ;;"#;
    for version in ["0.170.0", "0.171.0"] {
        let mut f = Fixture::open(
            "native-compact",
            &script_with("null", &[], cases).replace("0.167.0", version),
            Duration::from_secs(1),
        )
        .await;
        let mut first = turn(&f.thread, 1, "hello");
        first.app_context = vec![conn_provider::AppContextEntry {
            key: "note".into(),
            text: "external text".into(),
        }];
        f.session.start_turn(first).await.unwrap();
        f.until_terminal().await;
        f.session
            .start_turn(turn(&f.thread, 2, "/compact"))
            .await
            .unwrap();
        f.until_terminal().await;
        let frames = all_frames(&f);
        assert_eq!(
            frames
                .iter()
                .filter(|f| f["method"] == "turn/start")
                .count(),
            1
        );
        let restored = frames.iter().find(|f| f["method"] == "thread/inject_items");
        if version == "0.171.0" {
            assert!(restored.is_none());
            f.finish().await;
            continue;
        }
        let item = &restored.unwrap()["params"]["items"][0];
        assert_eq!(item["role"], "user");
        assert_eq!(
            item["content"][0]["text"],
            "<external_note>external text</external_note>"
        );
        f.finish().await;
    }
}

#[tokio::test]
async fn capacity_continues_one_run_without_repeating_the_user_message() {
    let cases = r#"    *'"method":"turn/start"'*'"input":[]'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"retry\"}}}"
      emit '{"method":"turn/completed","params":{"threadId":"th1","turn":{"id":"retry","status":"completed"}}}' ;;
    *'"method":"turn/start"'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"first\"}}}"
      emit '{"method":"turn/started","params":{"threadId":"th1","turn":{"id":"first"}}}'
      emit '{"method":"turn/completed","params":{"threadId":"th1","turn":{"id":"first","status":"failed","error":{"message":"at capacity","codexErrorInfo":"serverOverloaded"}}}}' ;;"#;
    let mut f = Fixture::open(
        "overload",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    f.session
        .start_turn(turn(&f.thread, 1, "once"))
        .await
        .unwrap();
    let events = f.until_terminal().await;
    let ends: Vec<_> = events
        .iter()
        .filter(|v| v["type"] == "turn.terminal")
        .collect();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0]["status"], "completed");
    let frames = all_frames(&f);
    let starts: Vec<_> = frames
        .iter()
        .filter(|f| f["method"] == "turn/start")
        .collect();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0]["params"]["input"][0]["text"], "once");
    assert_eq!(starts[1]["params"]["input"], json!([]));
    assert_eq!(
        starts[1]["params"]["threadId"],
        starts[0]["params"]["threadId"]
    );
    f.finish().await;
}

#[tokio::test]
async fn failing_turn_uses_all_exhausted_account_windows() {
    let cases = r#"    *'"method":"turn/start"'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"limited\"}}}"
      emit '{"method":"turn/started","params":{"threadId":"th1","turn":{"id":"limited"}}}'
      emit '{"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"codex","primary":{"usedPercent":100,"resetsAt":2000000000},"secondary":{"usedPercent":100,"resetsAt":2000000999}}}}'
      emit '{"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"other","primary":{"usedPercent":100,"resetsAt":2222222222}}}}'
      emit '{"method":"turn/completed","params":{"threadId":"th1","turn":{"id":"limited","status":"failed","error":{"message":"limit","codexErrorInfo":"usageLimitExceeded"}}}}' ;;"#;
    let mut f = Fixture::open(
        "limit-reset",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    f.session
        .start_turn(turn(&f.thread, 1, "hello"))
        .await
        .unwrap();
    let events = f.until_terminal().await;
    let end = events
        .iter()
        .find(|v| v["type"] == "turn.terminal")
        .unwrap();
    assert_eq!(
        end["failure"]["resetAt"],
        conn_provider_support::ids::iso_from_ms(2_000_000_999_000)
    );
    f.finish().await;
}

/// `turn_failure_roundtrip`: a spent allowance without a reset time, through the account read and the mapper. The HTTP
/// 429 of a connection error is then a spent quota, not a passing limit.
#[tokio::test]
async fn turn_failure_roundtrip_takes_a_spent_window_from_the_account() {
    for (limits, reason) in [
        (
            r#"{"limitId":"codex","primary":{"usedPercent":100}}"#,
            "quota_exhausted",
        ),
        (
            r#"{"limitId":"codex","individualLimit":{"remainingPercent":0}}"#,
            "quota_exhausted",
        ),
        (
            r#"{"limitId":"codex","primary":{"usedPercent":40}}"#,
            "rate_limited",
        ),
    ] {
        let cases = r#"    *'"method":"account/rateLimits/read"'*) emit "{\"id\":$id,\"result\":{\"rateLimits\":LIMITS}}" ;;
    *'"method":"turn/start"'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"limited\"}}}"
      emit '{"method":"turn/started","params":{"threadId":"th1","turn":{"id":"limited"}}}'
      emit '{"method":"turn/completed","params":{"threadId":"th1","turn":{"id":"limited","status":"failed","error":{"message":"stream closed","codexErrorInfo":{"responseStreamDisconnected":{"httpStatusCode":429}}}}}}' ;;"#
            .replace("LIMITS", &limits.replace('"', "\\\""));
        let mut f = Fixture::open(
            "limit-no-reset",
            &script_with("null", &[], &cases),
            Duration::from_secs(1),
        )
        .await;
        f.session
            .start_turn(turn(&f.thread, 1, "hello"))
            .await
            .unwrap();
        let events = f.until_terminal().await;
        let end = events
            .iter()
            .find(|v| v["type"] == "turn.terminal")
            .unwrap();
        assert_eq!(end["failure"]["reason"], reason, "{limits}");
        assert_eq!(end["failure"]["class"], "usage_limit");
        f.finish().await;
    }
}

#[tokio::test]
async fn stop_confirms_retained_processes_without_ending_the_completed_run_twice() {
    let cases = r#"    *'"method":"turn/start"'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"command\"}}}"
      emit '{"method":"turn/started","params":{"threadId":"th1","turn":{"id":"command"}}}'
      emit '{"method":"item/started","params":{"threadId":"th1","turnId":"command","item":{"type":"commandExecution","id":"cmd","command":"echo test","processId":"42","status":"inProgress"}}}'
      emit '{"method":"turn/completed","params":{"threadId":"th1","turn":{"id":"command","status":"completed"}}}' ;;
    *'"method":"thread/backgroundTerminals/list"'*) emit "{\"id\":$id,\"result\":{\"data\":[{\"processId\":\"42\"}],\"nextCursor\":null}}" ;;
    *'"method":"thread/backgroundTerminals/terminate"'*) emit "{\"id\":$id,\"result\":{\"terminated\":true}}" ;;"#;
    let mut f = Fixture::open(
        "idle-stop",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    let input = turn(&f.thread, 1, "hello");
    f.session.start_turn(input).await.unwrap();
    let events = f.until_terminal().await;
    let end = events
        .iter()
        .find(|v| v["type"] == "turn.terminal")
        .unwrap();
    assert_eq!(end["status"], "completed");
    f.session
        .stop_background_work(InterruptInput {
            provider_thread: f.thread.clone(),
            provider_turn_id: from_json(end["providerTurnId"].clone()).unwrap(),
        })
        .await
        .unwrap();
    let mut tail = Vec::new();
    while let Ok(event) = f.events.try_recv() {
        tail.push(serde_json::to_value(event).unwrap());
    }
    assert!(
        tail.iter()
            .any(|e| e["turnItem"]["status"] == "interrupted")
    );
    assert!(!tail.iter().any(|e| e["type"] == "turn.terminal"));
    let frames = all_frames(&f);
    assert!(
        frames
            .iter()
            .any(|v| v["method"] == "thread/backgroundTerminals/terminate"
                && v["params"]["processId"] == "42")
    );
    f.finish().await;
}

#[tokio::test]
async fn mcp_oauth_retry_preserves_the_callback_until_native_completion() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = r#"    *'"method":"mcpServerStatus/list"'*)
      if test -e "$0.connected"; then state=connected; else state=needsAuth; fi
      emit "{\"id\":$id,\"result\":{\"data\":[{\"name\":\"calendar\",\"runtimeStatus\":\"$state\",\"tools\":{}}]}}" ;;
    *'"method":"mcpServer/oauth/login"'*)
      attempts=$((${attempts:-0} + 1))
      emit "{\"id\":$id,\"result\":{\"authorizationUrl\":\"https://provider.test/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3APORT%2Fcallback&state=state$attempts\"}}" ;;
    *'"method":"test/finishLogin"'*)
      touch "$0.connected"
      emit '{"method":"mcpServer/oauthLogin/completed","params":{"name":"calendar","success":true}}'
      emit "{\"id\":$id,\"result\":{}}" ;;"#.replace("PORT",&port.to_string());
    let f = Fixture::open(
        "mcp-signin",
        &script_with("null", &[], &script),
        Duration::from_secs(1),
    )
    .await;
    let url = f
        .session
        .start_mcp_sign_in(f.thread.clone(), "calendar".into())
        .await
        .unwrap()
        .unwrap();
    assert!(url.starts_with("https://provider.test/"));
    let retry = f
        .session
        .start_mcp_sign_in(f.thread.clone(), "calendar".into())
        .await
        .unwrap();
    assert_eq!(retry.as_deref(), Some(url.as_str()));
    let wrong = format!("http://127.0.0.1:{port}/callback?code=c&state=wrong");
    assert!(
        f.session
            .complete_mcp_sign_in(f.thread.clone(), "calendar".into(), wrong)
            .await
            .is_err()
    );
    let server = f.provider.server.clone();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut data = [0; 512];
        let n = socket.read(&mut data).await.unwrap();
        assert!(
            std::str::from_utf8(&data[..n])
                .unwrap()
                .starts_with("GET /callback?code=c&state=state1 HTTP/1.1")
        );
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        server.request("test/finishLogin", json!({})).await.unwrap();
    });
    let callback = format!("http://127.0.0.1:{port}/callback?code=c&state=state1");
    f.session
        .complete_mcp_sign_in(f.thread.clone(), "calendar".into(), callback.clone())
        .await
        .unwrap();
    handle.await.unwrap();
    assert!(
        f.session
            .complete_mcp_sign_in(f.thread.clone(), "calendar".into(), callback)
            .await
            .is_err()
    );
    assert!(
        f.session
            .start_mcp_sign_in(f.thread.clone(), "calendar".into())
            .await
            .unwrap()
            .is_none()
    );
    let frames = all_frames(&f);
    let logins: Vec<_> = frames
        .iter()
        .filter(|v| v["method"] == "mcpServer/oauth/login")
        .collect();
    assert_eq!(logins.len(), 1);
    assert_eq!(
        logins[0]["params"],
        json!({"name":"calendar","threadId":"th1"})
    );
    f.finish().await;
}

#[tokio::test]
async fn closing_resume_waits_for_thread_closed_and_interrupts_an_unowned_goal() {
    let cases = r#"    *'"method":"thread/resume"'*)
      if test ! -e "$0.retry"; then
        touch "$0.retry"
        emit "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"thread th1 is closing\"}}"
        emit '{"method":"thread/closed","params":{"threadId":"th1"}}'
      else
        emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th1\",\"updatedAt\":2}}}"
        emit '{"method":"thread/goal/updated","params":{"threadId":"th1","goal":{"threadId":"th1","objective":"keep working","status":"active","tokensUsed":0,"timeUsedSeconds":1,"createdAt":1,"updatedAt":2}}}'
        emit '{"method":"turn/started","params":{"threadId":"th1","turn":{"id":"orphan","status":"inProgress"}}}'
      fi ;;"#;
    let f = Fixture::open(
        "closing-goal",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    let fresh = f.second_session().await;
    fresh
        .resume_thread(conn_provider::ResumeThreadInput {
            provider_thread: f.thread.clone(),
            thread_id: Some("t1".into()),
            model_selection: Some(selection()),
            runtime_policy: Some(policy()),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let frames = all_frames(&f);
            if frames
                .iter()
                .any(|v| v["method"] == "turn/interrupt" && v["params"]["turnId"] == "orphan")
            {
                assert_eq!(
                    frames
                        .iter()
                        .filter(|v| v["method"] == "thread/resume")
                        .count(),
                    2
                );
                assert!(
                    frames
                        .iter()
                        .any(|v| v["method"] == "thread/goal/set"
                            && v["params"]["status"] == "paused")
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    fresh.close().await;
    f.finish().await;
}

#[tokio::test]
async fn live_steer_updates_tier_and_thread_name_only_after_codex_accepts_it() {
    use conn_provider::SteerInput;
    let cases = r#"    *'"method":"turn/start"'*) emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"steer\"}}}" ;;
    *'"method":"thread/settings/update"'*|*'"method":"turn/steer"'*) emit "{\"id\":$id,\"result\":{}}" ;;
    *'"method":"thread/name/set"'*'Changed'*)
      if test ! -e "$0.renamed"; then touch "$0.renamed"; emit "{\"id\":$id,\"error\":{\"code\":-32601,\"message\":\"failed\"}}"; else emit "{\"id\":$id,\"result\":{}}"; fi ;;"#;
    let f = Fixture::open(
        "tier-and-title",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    let input = turn(&f.thread, 1, "hello");
    f.session.start_turn(input.clone()).await.unwrap();
    for _ in 0..3 {
        f.session.rename_thread("Changed".into()).await.unwrap();
    }
    let selected = from_json(json!({"instanceId":"codex","model":"m","options":[{"id":"serviceTier","value":"priority"}]})).unwrap();
    f.session
        .steer_turn(SteerInput {
            thread_id: input.thread_id,
            run_id: input.run_id,
            provider_thread: f.thread.clone(),
            provider_turn_id: ids::provider_turn_id("codex", "steer").into(),
            message: input.message,
            model_selection: Some(selected),
            app_context: vec![],
        })
        .await
        .unwrap();
    let frames = all_frames(&f);
    let settings = frames
        .iter()
        .position(|v| v["method"] == "thread/settings/update")
        .unwrap();
    assert_eq!(frames[settings]["params"]["serviceTier"], "priority");
    assert_eq!(frames[settings + 1]["method"], "turn/steer");
    assert_eq!(
        frames
            .iter()
            .filter(|v| v["method"] == "thread/name/set" && v["params"]["name"] == "Changed")
            .count(),
        2
    );
    f.finish().await;
}

/// Hold the RPC reply until the mapper has actually recorded the echo. The next
/// steer must omit the recorded app note even though the first RPC returned an error.
#[tokio::test]
async fn recorded_steer_survives_an_rpc_error_without_resending_notes() {
    use conn_provider::{AppContextEntry, SteerInput, TurnMessage};

    let cases = r#"    *'"method":"turn/start"'*) emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"active\"}}}" ;;
    *'"method":"turn/steer"'*'"clientUserMessageId":"recorded"'*)
      steer_id=$id
      emit '{"method":"item/started","params":{"threadId":"th1","turnId":"active","item":{"type":"userMessage","id":"um","clientId":"recorded","content":[]}}}' ;;
    *'"method":"thread/name/set"'*'echo received'*)
      emit "{\"id\":$steer_id,\"error\":{\"code\":-32600,\"message\":\"turn ended\"}}"
      emit "{\"id\":$id,\"result\":{}}" ;;
    *'"method":"thread/name/set"'*'check cleanup'*)
      emit '{"method":"item/completed","params":{"threadId":"th1","turnId":"active","item":{"type":"userMessage","id":"um2","clientId":"unrecorded","content":[]}}}'
      emit '{"method":"turn/completed","params":{"threadId":"th1","turn":{"id":"active","status":"completed"}}}'
      emit "{\"id\":$id,\"result\":{}}" ;;
    *'"method":"turn/steer"'*) emit "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"turn ended\"}}" ;;"#;
    let mut f = Fixture::open(
        "recorded-error",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    let input = turn(&f.thread, 1, "Work.");
    f.session.start_turn(input.clone()).await.unwrap();
    let steer = |id: &str| SteerInput {
        thread_id: input.thread_id.clone(),
        run_id: input.run_id.clone(),
        provider_thread: f.thread.clone(),
        provider_turn_id: ids::provider_turn_id("codex", "active").into(),
        message: TurnMessage::user(id.into(), "Update".into(), vec![]),
        model_selection: None,
        app_context: vec![AppContextEntry {
            key: "note".into(),
            text: "Ready".into(),
        }],
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(f.session.steer_turn(steer("recorded")), async {
            // The scripted server answers only after this barrier, independent of task scheduling.
            for status in ["pending", "completed"] {
                let events = crate::session::tests::until(&mut f.events, "steer.updated").await;
                let update = events.last().unwrap();
                assert_eq!(update["messageId"], "recorded");
                assert_eq!(update["status"], status);
            }
            f.session
                .rename_thread("echo received".into())
                .await
                .unwrap();
        })
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(f.session.steer_turn(steer("unrecorded")).await.is_err());
    let frames = all_frames(&f);
    let inputs: Vec<_> = frames
        .iter()
        .filter(|v| v["method"] == "turn/steer")
        .map(|v| v["params"]["input"].as_array().unwrap().len())
        .collect();
    assert_eq!(inputs, [2, 1]);
    // A later echo cannot complete a registration that the RPC error already cleared.
    f.session
        .rename_thread("check cleanup".into())
        .await
        .unwrap();
    let events = f.until_terminal().await;
    let updates: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "steer.updated")
        .map(|e| {
            (
                e["messageId"].as_str(),
                e["status"].as_str(),
                e["atPromptStart"].as_bool(),
            )
        })
        .collect();
    assert_eq!(
        updates,
        [
            (Some("unrecorded"), Some("pending"), None),
            (Some("unrecorded"), Some("completed"), None),
        ]
    );
    f.finish().await;
}

#[tokio::test]
async fn steer_stays_pending_until_codex_records_it() {
    use conn_provider::{ProviderEvent, SteerInput, SteerStatus};

    for (name, recorded, rejected, end_status) in [
        ("recorded", true, false, "completed"),
        ("dropped-on-stop", false, false, "interrupted"),
        ("rejected", false, true, "completed"),
    ] {
        let steer_reply = if rejected {
            r#"emit "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"no active turn to steer\"}}""#
                .to_owned()
        } else if recorded {
            // Codex can record a steer before it answers the request.
            format!(
                r#"emit '{{"method":"item/started","params":{{"threadId":"th1","turnId":"steer-{name}","item":{{"type":"userMessage","id":"um-1","clientId":"m-steer-{name}","content":[{{"type":"text","text":"Use the smaller change."}}]}}}}}}'
      emit '{{"method":"item/completed","params":{{"threadId":"th1","turnId":"steer-{name}","item":{{"type":"userMessage","id":"um-1","clientId":"m-steer-{name}","content":[{{"type":"text","text":"Use the smaller change."}}]}}}}}}'
      emit "{{\"id\":$id,\"result\":{{\"turnId\":\"steer-{name}\"}}}}""#
            )
        } else {
            format!(r#"emit "{{\"id\":$id,\"result\":{{\"turnId\":\"steer-{name}\"}}}}""#)
        };
        let cases = format!(
            r#"    *'"method":"turn/start"'*)
      emit "{{\"id\":$id,\"result\":{{\"turn\":{{\"id\":\"steer-{name}\"}}}}}}"
      emit '{{"method":"turn/started","params":{{"threadId":"th1","turn":{{"id":"steer-{name}","status":"inProgress"}}}}}}' ;;
    *'"method":"turn/steer"'*)
      {steer_reply}
      emit '{{"method":"turn/completed","params":{{"threadId":"th1","turn":{{"id":"steer-{name}","status":"{end_status}"}}}}}}' ;;"#
        );
        let mut f = Fixture::open(
            &format!("steer-delivery-{name}"),
            &script_with("null", &[], &cases),
            Duration::from_secs(1),
        )
        .await;
        let input = turn(&f.thread, 1, "Work.");
        f.session.start_turn(input.clone()).await.unwrap();
        let mut steer_msg = input.message.clone();
        steer_msg.message_id = format!("m-steer-{name}").into();
        steer_msg.text = "Use the smaller change.".into();
        let steered = f
            .session
            .steer_turn(SteerInput {
                thread_id: input.thread_id.clone(),
                run_id: input.run_id.clone(),
                provider_thread: f.thread.clone(),
                provider_turn_id: ids::provider_turn_id("codex", &format!("steer-{name}")).into(),
                message: steer_msg,
                model_selection: None,
                app_context: vec![],
            })
            .await;
        assert_eq!(steered.is_err(), rejected, "scenario {name}");

        let mut steers = Vec::new();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), f.events.recv())
                .await
                .expect("event before timeout")
                .expect("event stream open");
            match ev {
                ProviderEvent::SteerUpdated {
                    message_id,
                    status,
                    at_prompt_start,
                    ..
                } => steers.push((message_id.as_str().to_owned(), status, at_prompt_start)),
                ProviderEvent::TurnTerminal(_) => break,
                _ => {}
            }
        }
        while let Ok(ev) = f.events.try_recv() {
            if let ProviderEvent::SteerUpdated {
                message_id,
                status,
                at_prompt_start,
                ..
            } = ev
            {
                steers.push((message_id.as_str().to_owned(), status, at_prompt_start));
            }
        }
        let frames = all_frames(&f);
        let steer_frame = frames
            .iter()
            .find(|v| v["method"] == "turn/steer")
            .expect("turn/steer frame");
        assert_eq!(
            steer_frame["params"]["clientUserMessageId"],
            format!("m-steer-{name}")
        );

        let expected = if recorded {
            vec![
                (format!("m-steer-{name}"), SteerStatus::Pending, None),
                (
                    format!("m-steer-{name}"),
                    SteerStatus::Completed,
                    Some(true),
                ),
            ]
        } else if rejected {
            vec![
                (format!("m-steer-{name}"), SteerStatus::Pending, None),
                (format!("m-steer-{name}"), SteerStatus::Completed, None),
            ]
        } else {
            // Still pending at the end means unread: the engine cancels or resends it.
            vec![(format!("m-steer-{name}"), SteerStatus::Pending, None)]
        };
        assert_eq!(steers, expected, "scenario {name}");
        f.finish().await;
    }
}

/// A model Codex reports gets the Cyber Access program only where it offers one. A thread's
/// saved program still goes out once Codex no longer reports its model, and without one nothing
/// does.
#[tokio::test]
async fn a_turn_sends_the_cyber_program_its_model_offers_or_the_thread_saved() {
    let plain = json!({"slug": "unsupported", "capabilities": {"optionDescriptors": []}});
    let eligible = json!({"slug": "eligible", "capabilities": {"optionDescriptors": [
        {"id": "cyberAccessProgram", "type": "select"}]}});
    let saved = json!([{"id": "cyberAccessProgram", "value": "standard"}]);
    let (listed, gone, unread) = (json!([eligible, plain]), json!([plain]), json!([]));
    // Two turns of one thread each: what Codex reports, the model, its options.
    let threads = [
        [(&listed, "eligible", &saved), (&gone, "eligible", &saved)],
        [(&listed, "eligible", &saved), (&unread, "eligible", &saved)],
        [
            (&listed, "eligible", &saved),
            (&gone, "unsupported", &saved),
        ],
        [(&listed, "eligible", &unread), (&gone, "eligible", &unread)],
    ];
    let standard = Some("standard");
    let expected = [[standard; 2], [standard; 2], [standard, None], [None; 2]];
    for (at, (turns, expected)) in threads.into_iter().zip(expected).enumerate() {
        let name = format!("cyber-{at}");
        let mut f = Fixture::open(&name, &script("null", &[]), Duration::from_secs(1)).await;
        for (n, (models, model, options)) in (1..).zip(turns) {
            crate::lock(&f.provider.status)["models"] = models.clone();
            let mut input = turn(&f.thread, n, "hello");
            input.model_selection =
                from_json(json!({"instanceId": "codex", "model": model, "options": options}))
                    .unwrap();
            // The simple fixture reuses its native turn id: inspect the request before closing.
            f.session.start_turn(input).await.unwrap();
            if n == 1 {
                f.until_terminal().await;
            }
        }
        let frames = all_frames(&f);
        let sent: Vec<_> = frames
            .iter()
            .filter(|v| v["method"] == "turn/start")
            .map(|v| v["params"]["cyberAccessProgram"].as_str())
            .collect();
        assert_eq!(sent, expected, "{name}");
        f.finish().await;
    }
}

#[tokio::test]
async fn an_unbroken_stream_flushes_before_its_final_item() {
    let cases = r#"    *'"method":"turn/start"'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"stream\"}}}"
      emit '{"method":"turn/started","params":{"threadId":"th1","turn":{"id":"stream"}}}'
      while test ! -e "$0.flushed"; do
        emit '{"method":"item/agentMessage/delta","params":{"threadId":"th1","turnId":"stream","itemId":"answer","delta":"hello "}}'
        sleep 0.005
      done
      emit '{"method":"turn/completed","params":{"threadId":"th1","turn":{"id":"stream","status":"completed"}}}' ;;"#;
    let mut f = Fixture::open(
        "stream-flush",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    f.session
        .start_turn(turn(&f.thread, 1, "hello"))
        .await
        .unwrap();
    let events = tokio::time::timeout(
        Duration::from_secs(2),
        crate::session::tests::until(&mut f.events, "turn_item.updated"),
    )
    .await
    .unwrap();
    assert!(events.iter().any(|v| {
        v["turnItem"]["text"]
            .as_str()
            .is_some_and(|s| s.contains("hello"))
    }));
    std::fs::write(f.dir.join("codex.flushed"), "").unwrap();
    f.until_terminal().await;
    f.finish().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn slow_attachment_reads_allow_native_controls_on_the_same_runtime() {
    let f = Fixture::open(
        "attachment-io",
        &script("null", &[]),
        Duration::from_secs(1),
    )
    .await;
    let fifo = f.dir.join("slow.png");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut input = turn(&f.thread, 1, "inspect");
    input.message.attachments = from_json(json!([{"type":"image","id":"slow","name":"image.png","mimeType":"image/png","sizeBytes":3}])).unwrap();
    let (controlled, control) = std::sync::mpsc::channel();
    // The fallback releases a synchronous read so a regression fails instead of hanging.
    let writer = std::thread::spawn(move || {
        let while_waiting = control.recv_timeout(Duration::from_secs(4)).is_ok();
        std::fs::write(fifo, [1, 2, 3]).unwrap();
        while_waiting
    });
    let (started, ()) = tokio::join!(biased;
        f.session.start_turn(input),
        async {
            f.session.rename_thread("renamed while reading".into()).await.unwrap();
            let _ = controlled.send(());
        }
    );
    started.unwrap();
    assert!(
        writer.join().unwrap(),
        "native rename waited for the attachment read"
    );
    let frames = all_frames(&f);
    let started = frames.iter().find(|f| f["method"] == "turn/start").unwrap();
    assert!(
        started["params"]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["url"] == "data:image/png;base64,AQID")
    );
    f.finish().await;
}

#[tokio::test]
async fn stray_non_json_stdout_line_does_not_kill_pending_request() {
    let cases = r#"    *'"method":"turn/start"'*)
      emit "warning: codex shim update available"
      emit '{"unexpected":true}'
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"t-stray\"}}}"
      emit '{"method":"turn/started","params":{"threadId":"th1","turn":{"id":"t-stray"}}}'
      emit '{"method":"turn/completed","params":{"threadId":"th1","turn":{"id":"t-stray","status":"completed"}}}' ;;"#;
    let mut f = Fixture::open(
        "stray-stdout",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    f.session
        .start_turn(turn(&f.thread, 1, "hello"))
        .await
        .unwrap();
    let _ = f.until_terminal().await;
    f.finish().await;
}

#[tokio::test]
async fn unloading_a_thread_also_unloads_its_idle_native_subagents() {
    let cases = r#"    *'"method":"turn/start"'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"parent-turn\"}}}"
      emit '{"method":"turn/started","params":{"threadId":"th1","turn":{"id":"parent-turn"}}}'
      emit '{"method":"item/started","params":{"threadId":"th1","turnId":"parent-turn","item":{"type":"subAgentActivity","id":"a1","kind":"started","agentThreadId":"sub1","agentPath":"/root/helper"}}}'
      emit '{"method":"turn/started","params":{"threadId":"sub1","turn":{"id":"sub-turn"}}}'
      emit '{"method":"turn/completed","params":{"threadId":"sub1","turn":{"id":"sub-turn","status":"completed"}}}'
      emit '{"method":"turn/completed","params":{"threadId":"th1","turn":{"id":"parent-turn","status":"completed"}}}' ;;
    *'"method":"thread/unsubscribe"'*) emit "{\"id\":$id,\"result\":{}}" ;;"#;
    let mut f = Fixture::open(
        "unload-subagents",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    // A second session keeps the shared app-server alive when `f.session` closes.
    let witness = f.second_session().await;
    f.session
        .start_turn(turn(&f.thread, 1, "hello"))
        .await
        .unwrap();
    let parent_turn_id = ids::provider_turn_id(DRIVER, "parent-turn");
    loop {
        let events = f.until_terminal().await;
        if events
            .iter()
            .any(|e| e["type"] == "turn.terminal" && e["providerTurnId"] == parent_turn_id)
        {
            break;
        }
    }
    f.session.close().await;
    let frames = all_frames(&f);
    let unsubscribed: Vec<&str> = frames
        .iter()
        .filter(|v| v["method"] == "thread/unsubscribe")
        .filter_map(|v| v["params"]["threadId"].as_str())
        .collect();
    assert!(
        unsubscribed.contains(&"th1") && unsubscribed.contains(&"sub1"),
        "expected both parent and idle subagent to be unsubscribed, got: {unsubscribed:?}"
    );
    witness.close().await;
    let _ = std::fs::remove_dir_all(&f.dir);
}

#[tokio::test]
async fn a_turn_names_the_model_its_thread_was_started_or_resumed_with() {
    let cases = r#"    *'"method":"thread/start"'*) emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th1\"},\"model\":\"started\"}}" ;;
    *'"method":"thread/resume"'*) emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th1\"},\"model\":\"resumed\"}}" ;;
    *'"method":"turn/start"'*)
      turn=$((${turn:-0} + 1))
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"tu$turn\"}}}"
      emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"th1\",\"turn\":{\"id\":\"tu$turn\",\"status\":\"completed\"}}}" ;;"#;
    let mut f = Fixture::open(
        "loaded-model",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    for (n, model) in [(1, "started"), (2, "resumed")] {
        if model == "resumed" {
            f.session
                .resume_thread(ResumeThreadInput {
                    provider_thread: f.thread.clone(),
                    thread_id: Some("t1".into()),
                    model_selection: Some(selection()),
                    runtime_policy: Some(policy()),
                })
                .await
                .unwrap();
        }
        f.session
            .start_turn(turn(&f.thread, n, "hello"))
            .await
            .unwrap();
        let events = f.until_terminal().await;
        let completed = events
            .iter()
            .find(|e| e["providerTurn"]["status"] == "completed")
            .expect("the completed provider turn");
        assert_eq!(completed["providerTurn"]["model"], model);
    }
    f.finish().await;
}

#[tokio::test]
async fn a_lost_turn_start_reply_is_not_proof_the_request_was_unsent() {
    let cases = r#"    *'"method":"turn/start"'*) exit 0 ;;"#;
    let f = Fixture::open(
        "lost-start",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    let error = f
        .session
        .start_turn(turn(&f.thread, 1, "one prompt"))
        .await
        .unwrap_err();
    assert_eq!(error, ProviderError::SessionStopped);
    assert_eq!(
        all_frames(&f)
            .iter()
            .filter(|v| v["method"] == "turn/start")
            .count(),
        1
    );
    f.session.close().await;
    let error = f
        .session
        .start_turn(turn(&f.thread, 2, "unsent"))
        .await
        .unwrap_err();
    assert_eq!(error, ProviderError::TurnNotSent);
    f.finish().await;
}

/// The engine reuses a live session whose request did not change, so only the next turn's own
/// reload tells it the model the new process runs.
#[tokio::test]
async fn a_turn_after_an_app_server_restart_names_the_reloaded_model() {
    // Each process serves one turn: the first reroutes it and exits once it ended.
    let cases = r#"    *'"method":"thread/start"'*) first=1; emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th1\"},\"model\":\"gpt-6-luna\"}}" ;;
    *'"method":"thread/resume"'*) emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th1\"},\"model\":\"gpt-6-luna\"}}" ;;
    *'"method":"turn/start"'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"tu$$\"}}}"
      [ -z "$first" ] || emit "{\"method\":\"model/rerouted\",\"params\":{\"threadId\":\"th1\",\"turnId\":\"tu$$\",\"toModel\":\"gpt-6-astra\"}}"
      emit "{\"method\":\"thread/tokenUsage/updated\",\"params\":{\"threadId\":\"th1\",\"turnId\":\"tu$$\",\"tokenUsage\":{\"total\":{\"totalTokens\":12,\"inputTokens\":10,\"outputTokens\":2},\"last\":{\"totalTokens\":12,\"inputTokens\":10,\"outputTokens\":2}}}}"
      emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"th1\",\"turn\":{\"id\":\"tu$$\",\"status\":\"completed\"}}}"
      [ -z "$first" ] || exit 0 ;;"#;
    let mut f = Fixture::open(
        "restart-model",
        &script_with("null", &[], cases),
        Duration::from_secs(1),
    )
    .await;
    for (n, model) in [(1, "gpt-6-astra"), (2, "gpt-6-luna")] {
        f.session
            .start_turn(turn(&f.thread, n, "hello"))
            .await
            .unwrap();
        let events = f.until_terminal().await;
        let completed = events
            .iter()
            .map(|e| &e["providerTurn"])
            .find(|t| t["status"] == "completed")
            .expect("the completed provider turn");
        assert_eq!(completed["model"], model);
        assert_eq!(completed["turnTokenUsage"]["models"], json!([model]));
        if n == 1 {
            tokio::time::timeout(Duration::from_secs(10), async {
                while f.provider.server.generation().is_some() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the first app-server exited");
        }
    }
    let frames = all_frames(&f);
    let count = |method: &str| frames.iter().filter(|v| v["method"] == method).count();
    assert_eq!((count("thread/start"), count("thread/resume")), (1, 1));
    f.finish().await;
}

/// `thread/realtime/*` as Codex 0.180.0 answers it: the offer's `s=` line picks what happens.
/// Every stop gets one `closed`. For `s=late` and `s=deaf` Codex falls behind: the frames of
/// the whole call, or those after its answer, come once `<script>.go` exists or the thread
/// gets another start, in order. For `s=speaks` and `s=speaks slowly` people talk: a stop
/// completes the last segments and saves them for the next turn before the `closed`, for the
/// second only once `<script>.go` exists. For `s=stubborn` Codex is behind as well and refuses the first
/// stop, so the call goes on. For `s=unload` it ends the call by unloading the thread. `s=doomed` refuses it and exits. `<script>.hold` keeps a
/// `thread/resume` waiting, and all input behind it. In an `s=asks` call Codex starts the turn
/// `vt<n>` for a spoken request by itself, and takes no steer into it: one that says `too late`
/// finds the turn ended. In an `s=hints` call it only announces a request that it never takes, and
/// says so again when a compaction starts. It reports a thread's settings when that is resumed. While
/// `<script>.strict` exists it refuses new ones, and while `<script>.stale` does it answers as if it
/// took them, and keeps the old. A text that `joins` gets the last such turn as its own.
const REALTIME: &str = r#"    *'"method":"thread/start"'*)
      n=$((${n:-0} + 1))
      emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th$n\",\"createdAt\":1,\"updatedAt\":2}}}" ;;
    *'"method":"thread/realtime/'*)
      th=$(printf '%s' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
      say() { emit "{\"method\":\"thread/realtime/$1\",\"params\":{\"threadId\":\"$th\"$2}}"; }
      ok() { emit "{\"id\":$id,\"result\":{}}"; }
      started() { say started ',"realtimeSessionId":"rt","version":"v3"'; }
      answer() { say sdp ",\"sdp\":\"v=0\\r\\ns=answer-$1\\r\\na=ice-pwd:synthetic-pwd\\r\\n\""; }
      closed() { say closed ',"reason":"requested"'; }
      item() { say "item/$1" ",\"item\":{\"id\":\"$2\",\"realtimeSessionId\":\"rt-$th-$spoken\",$3}"; }
      segment() { item completed "$1" "\"type\":\"transcriptSegment\",\"role\":\"$2\",\"text\":\"$3\""; }
      last_words() {
        segment i3 assistant 'Yes. '
        segment i3 assistant 'Yes. '
        segment i4 assistant 'Yes. '
        item completed i5 '"type":"sessionInputSaved","reason":"sessionEnd","sourceEventIds":["e1"],"inputItemId":"n1","input":"<realtime_delegation>WRAPPER</realtime_delegation>"'
        item completed i6 '"type":"realtimeSessionClosed","outcome":"ended"'
        closed
      }
      case "$line" in
        *'"method":"thread/realtime/stop"'*)
          if [ "${refuse:-0}" != 0 ]; then
            emit "{\"id\":$id,\"error\":{\"code\":-32603,\"message\":\"failed to stop realtime conversation: synthetic-secret\"}}"
            if [ "$refuse" = exit ]; then exit 1; fi
            refuse=0
            continue
          fi
          ok
          if [ "${speaks:-}" = "$th" ]; then speaks=; last_words; continue; fi
          if [ "${speaks:-}" = "$th slowly" ]; then
            speaks=
            ( while [ ! -e "$0.go" ]; do sleep 0.02; done; last_words ) &
            continue
          fi
          tail=1
          if [ "${behind:-}" = "$th" ]; then
            (
              while [ ! -e "$0.go" ]; do sleep 0.02; done
              if [ "$missed" = unload ]; then
                emit "{\"method\":\"thread/closed\",\"params\":{\"threadId\":\"$th\"}}"
              else
                if [ "$missed" = all ]; then started; answer stale; fi
                say error ',"message":"stale"'
                closed
              fi
              : > "$0.done"
            ) &
          else closed; fi ;;
        *)
          if [ "${behind:-}" = "$th" ]; then
            if [ "${tail:-0}" = 1 ]; then
              : > "$0.go"
              while [ ! -e "$0.done" ]; do sleep 0.02; done
            else started; answer stale; fi
            behind=
          fi
          case "$line" in
            *'s=before'*) started; answer before; ok ;;
            *'s=speaks'*)
              spoken=$((${spoken:-0} + 1))
              speaks=$th
              case "$line" in *'s=speaks slowly'*) speaks="$th slowly" ;; esac
              ok; started; answer speaks
              item started i1 '"type":"transcriptSegment","role":"user","text":""'
              say item/transcript/delta ',"itemId":"i1","delta":"DELTA"'
              say transcript/done ',"role":"user","text":"DONE"'
              segment i1 user 'Deploy with api_key=synthetic-key-123 '
              segment i1 user 'Deploy with api_key=synthetic-key-123 '
              segment i2 user 'Yes. ' ;;
            *'s=asks'*)
              asked=$((${asked:-0} + 1))
              ok; started; answer asks
              emit "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"$th\",\"turn\":{\"id\":\"vt$asked\",\"status\":\"inProgress\",\"startedAt\":1}}}" ;;
            *'s=hints'*) ok; started; answer hints; say itemAdded ',"item":{"type":"handoff_request","handoff_id":"d1"}' ;;
            *'s=silent'*) ok ;;
            *'s=mute'*) ;;
            *'s=late'*) behind=$th; missed=all; ok ;;
            *'s=stubborn'*) behind=$th; missed=all; refuse=1; ok ;;
            *'s=unload'*) behind=$th; missed=unload; ok ;;
            *'s=doomed'*) refuse=exit; ok; started; answer doomed ;;
            *'s=deaf'*) behind=$th; missed=end; ok; started; answer deaf ;;
            *'s=broken'*) ok; say error ',"message":"401 synthetic-secret http://private.invalid/v1/live"' ;;
            *'s=breaks later'*) ok; started; answer later; say error ',"message":"synthetic-secret"' ;;
            *'s=hangs up'*) ok; started; answer remote; say closed ',"reason":"transport_closed"' ;;
            *'s=unknown'*) emit "{\"id\":$id,\"error\":{\"code\":-32601,\"message\":\"synthetic-secret\"}}" ;;
            *'s=huge'*) ok; started; say sdp ",\"sdp\":\"$(head -c 70000 /dev/zero | tr '\0' 'x')\"" ;;
            *'s=crash'*) ok; started; answer crash; exit 1 ;;
            *) ok; say transcript/delta ',"delta":"synthetic-secret","role":"user"'; started; answer after ;;
          esac ;;
      esac ;;
    *'"method":"thread/resume"'*)
      while [ -e "$0.hold" ]; do sleep 0.02; done
      emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th1\"}${held:-}}}" ;;
    *'"method":"thread/settings/update"'*)
      if [ -e "$0.strict" ]; then emit "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"synthetic-secret\"}}"
      else
        if [ ! -e "$0.stale" ]; then held=$(printf '%s' "$line" | sed 's/.*"params":{\(.*\)}}$/,\1/; s/"sandboxPolicy"/"sandbox"/; s/"threadId":"[^"]*"/"seen":1/'); fi
        emit "{\"id\":$id,\"result\":{}}"
      fi ;;
    *'"method":"thread/compact/start"'*)
      emit '{"method":"thread/realtime/itemAdded","params":{"threadId":"th1","item":{"type":"handoff_request","handoff_id":"d1"}}}'
      emit "{\"id\":$id,\"result\":{}}"
      emit '{"method":"turn/started","params":{"threadId":"th1","turn":{"id":"compact"}}}'
      emit '{"method":"item/completed","params":{"threadId":"th1","turnId":"compact","item":{"id":"cc","type":"contextCompaction"}}}'
      emit '{"method":"turn/completed","params":{"threadId":"th1","turn":{"id":"compact","status":"completed"}}}' ;;
    *'"method":"turn/steer"'*'too late'*)
      emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"th1\",\"turn\":{\"id\":\"vt$asked\",\"status\":\"completed\",\"completedAt\":4}}}"
      emit "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"synthetic-secret v=0 a=candidate:1\"}}" ;;
    *'"method":"turn/steer"'*)
      emit "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"synthetic-secret v=0\"}}" ;;
    *'"method":"turn/start"'*'joins'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"vt$asked\",\"startedAt\":null}}}"
      emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"th1\",\"turn\":{\"id\":\"vt$asked\",\"status\":\"completed\",\"completedAt\":4}}}" ;;
    *'"method":"turn/start"'*'hold'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"held\",\"startedAt\":null}}}" ;;"#;

fn offer(kind: &str) -> conn_provider::realtime::Sdp {
    conn_provider::realtime::Sdp::new(format!("v=0\r\ns={kind}\r\na=ice-pwd:synthetic-pwd\r\n"))
}

fn call(f: &Fixture, id: u64, kind: &str) -> conn_provider::realtime::StartCallInput {
    conn_provider::realtime::StartCallInput {
        call: id,
        provider_thread: f.thread.clone(),
        model_selection: selection(),
        runtime_policy: policy(),
        offer: offer(kind),
        history: vec![],
    }
}

fn count(f: &Fixture, method: &str) -> usize {
    all_frames(f)
        .iter()
        .filter(|frame| frame["method"] == method)
        .count()
}

/// How often the thread was loaded. A call also resumes the loaded thread to read its settings, and
/// then sends no configuration.
fn loads(f: &Fixture) -> usize {
    let loads =
        |frame: &&Value| frame["method"] == "thread/resume" && !frame["params"]["config"].is_null();
    all_frames(f).iter().filter(loads).count()
}

async fn end(call: conn_provider::realtime::StartedCall) -> conn_provider::realtime::CallEnd {
    tokio::time::timeout(Duration::from_secs(10), call.ended)
        .await
        .expect("the call ends")
        .expect("the end has a reason")
}

/// A turn Codex starts for a spoken request is handed to its run without a word to Codex, also
/// after the hang-up. Text cannot start beside it, a refused steer keeps Codex's text to itself, and
/// a turn that gets no run is stopped before the next text goes out.
#[tokio::test]
async fn realtime_handoff_once_on_the_wire() {
    let script = script_with("null", &[], REALTIME);
    let mut f = Fixture::open("handoff", &script, Duration::from_secs(1)).await;
    let asked = async |f: &mut Fixture| {
        let events = crate::session::tests::until(&mut f.events, "continuation.requested");
        let events = tokio::time::timeout(Duration::from_secs(10), events).await;
        let events = events.expect("the engine is asked for a run");
        events.last().expect("an event")["voiceTurn"].clone()
    };
    let up = f.session.start_call(call(&f, 1, "asks")).await.unwrap();
    assert_eq!(asked(&mut f).await, "vt1");
    f.session.stop_call(1).await;
    end(up).await;
    let mut spoken = turn(&f.thread, 1, "Spoken request");
    spoken.message.message_id = conn_provider::realtime::turn_message_id("vt1")
        .as_str()
        .into();
    spoken.message.created_by = conn_contract::OrchestrationV2Actor::Agent;
    spoken.message.creation_source = conn_contract::OrchestrationV2CreationSource::Provider;
    f.session.start_turn(spoken.clone()).await.unwrap();
    assert!(
        f.session.start_turn(spoken.clone()).await.is_err(),
        "one run takes it"
    );
    let steer = conn_provider::SteerInput {
        thread_id: "t1".into(),
        run_id: "r1".into(),
        provider_thread: f.thread.clone(),
        provider_turn_id: ids::provider_turn_id(DRIVER, "vt1").as_str().into(),
        message: conn_provider::TurnMessage::user("steer".into(), "and".into(), vec![]),
        model_selection: None,
        app_context: vec![],
    };
    let shown = f.session.steer_turn(steer).await.unwrap_err().to_string();
    assert!(!shown.contains("synthetic"), "{shown}");
    let stop = InterruptInput {
        provider_thread: f.thread.clone(),
        provider_turn_id: ids::provider_turn_id(DRIVER, "vt1").as_str().into(),
    };
    f.session.interrupt_turn(stop).await.unwrap();
    let events = f.until_terminal().await;
    assert_eq!(events.last().unwrap()["status"], "interrupted");
    assert_eq!(count(&f, "turn/start"), 0);

    // Nobody takes the next one.
    let up = f.session.start_call(call(&f, 2, "asks")).await.unwrap();
    assert_eq!(asked(&mut f).await, "vt2");
    f.session.refuse_voice_turn("vt2".into()).await;
    f.session.stop_call(2).await;
    end(up).await;
    f.session
        .start_turn(turn(&f.thread, 2, "typed"))
        .await
        .unwrap();
    let events = f.until_terminal().await;
    assert_eq!(events.last().unwrap()["status"], "completed");
    let order: Vec<_> = f
        .requests()
        .into_iter()
        .map(|frame| {
            json!([
                frame["method"],
                frame["params"]["turnId"].as_str().unwrap_or("-")
            ])
        })
        .filter(|frame| frame[0] == "turn/interrupt" || frame[0] == "turn/start")
        .collect();
    assert_eq!(
        order,
        [
            json!(["turn/interrupt", "vt1"]),
            json!(["turn/interrupt", "vt2"]),
            json!(["turn/start", "-"]),
        ]
    );
    f.finish().await;
}

/// Codex starts a spoken request's turn with what the thread holds. So the thread's current mode is
/// in force before every offer, also after a reload, and a thread that does not take it gets no call.
#[tokio::test]
async fn realtime_handoff_once_under_the_current_policy() {
    let script = script_with("null", &[], REALTIME);
    let mut f = Fixture::open("policy", &script, Duration::from_secs(1)).await;
    let mode = |runtime: &str, interaction: &str| -> conn_provider::RuntimePolicy {
        from_json(json!({"runtimeMode": runtime, "interactionMode": interaction, "cwd": "/tmp"}))
            .unwrap()
    };
    let mut wide = turn(&f.thread, 1, "typed");
    wide.runtime_policy = mode("full-access", "default");
    f.session.start_turn(wide).await.unwrap();
    f.until_terminal().await;

    // `call` asks with `approval-required`. Codex ends the first call by unloading the thread.
    std::fs::write(f.dir.join("codex.go"), "").unwrap();
    let first = f.session.start_call(call(&f, 1, "unload"));
    let stop = async {
        while count(&f, "thread/realtime/start") == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        f.session.stop_call(1).await;
    };
    let (ended, ()) = tokio::join!(first, stop);
    assert!(ended.is_err());
    let mut plan = call(&f, 2, "asks");
    plan.runtime_policy = mode("auto-accept-edits", "plan");
    let up = f.session.start_call(plan).await.unwrap();
    f.session.stop_call(2).await;
    end(up).await;
    let watched = [
        "turn/start",
        "thread/resume",
        "thread/settings/update",
        "thread/realtime/start",
    ];
    let order: Vec<_> = all_frames(&f)
        .into_iter()
        .filter(|frame| watched.contains(&frame["method"].as_str().unwrap_or_default()))
        .map(|frame| {
            let params = &frame["params"];
            json!([
                frame["method"],
                params["approvalPolicy"].as_str(),
                params["approvalsReviewer"],
                params["sandboxPolicy"]["type"]
                    .as_str()
                    .or(params["sandbox"].as_str()),
                params["collaborationMode"]["mode"]
            ])
        })
        .collect();
    let bare = |method: &str| json!([method, null, null, null, null]);
    assert_eq!(
        order,
        [
            json!(["turn/start", null, "user", "dangerFullAccess", "default"]),
            json!([
                "thread/settings/update",
                "untrusted",
                "user",
                "readOnly",
                "default"
            ]),
            // The loaded thread says what is in force.
            bare("thread/resume"),
            bare("thread/realtime/start"),
            // The reload does not bring the old limits back either.
            json!(["thread/resume", "on-request", "user", "read-only", null]),
            json!([
                "thread/settings/update",
                "on-request",
                "user",
                "workspaceWrite",
                "plan"
            ]),
            bare("thread/resume"),
            bare("thread/realtime/start"),
        ]
    );

    f.finish().await;

    let f = Fixture::open("policy-refused", &script, Duration::from_secs(1)).await;
    std::fs::write(f.dir.join("codex.strict"), "").unwrap();
    let refused = f.session.start_call(call(&f, 1, "asks")).await;
    assert_eq!(
        refused.unwrap_err(),
        conn_provider::realtime::CallFailure::Failed
    );
    assert_eq!(count(&f, "thread/settings/update"), 1);
    assert_eq!(count(&f, "thread/realtime/start"), 0, "no offer");
    std::fs::remove_file(f.dir.join("codex.strict")).unwrap();

    // Codex answers, and still holds what it had.
    f.session.start_call(call(&f, 2, "after")).await.unwrap();
    f.session.stop_call(2).await;
    std::fs::write(f.dir.join("codex.stale"), "").unwrap();
    let offers = count(&f, "thread/realtime/start");
    let mut wide = call(&f, 3, "after");
    wide.runtime_policy = mode("full-access", "default");
    let refused = f.session.start_call(wide).await;
    assert_eq!(
        refused.unwrap_err(),
        conn_provider::realtime::CallFailure::Failed
    );
    assert_eq!(count(&f, "thread/realtime/start"), offers, "no offer");
    f.finish().await;
}

/// A text can start just after Codex took a request and before its run did. Codex puts the text into
/// that turn, so the engine's request for a run is taken back and the text's run is the turn's one
/// owner. A text with a turn of its own leaves the request alone.
#[tokio::test]
async fn realtime_handoff_once_gives_an_asked_turn_to_the_text() {
    for joins in [true, false] {
        let script = script_with("null", &[], REALTIME);
        let mut f = Fixture::open("asked", &script, Duration::from_secs(1)).await;
        let up = f.session.start_call(call(&f, 1, "asks")).await.unwrap();
        f.session.stop_call(1).await;
        end(up).await;
        let text = if joins { "joins" } else { "typed" };
        f.session
            .start_turn(turn(&f.thread, 1, text))
            .await
            .unwrap();
        let events = f.until_terminal().await;
        let of = |kind: &str| -> Vec<Value> {
            let events = events.iter().filter(|event| event["type"] == kind);
            events.map(|event| event["voiceTurn"].clone()).collect()
        };
        assert_eq!(of("continuation.requested"), ["vt1"]);
        let taken: &[Value] = if joins { &[json!("vt1")] } else { &[] };
        assert_eq!(of("voice_turn.taken"), taken);
        let end = events.last().unwrap();
        assert_eq!(end["status"], "completed");
        let owner = if joins { "vt1" } else { "tu0" };
        assert_eq!(end["providerTurnId"], ids::provider_turn_id(DRIVER, owner));
        let mut spoken = turn(&f.thread, 2, "Spoken request");
        spoken.message.message_id = conn_provider::realtime::turn_message_id("vt1")
            .as_str()
            .into();
        spoken.message.created_by = conn_contract::OrchestrationV2Actor::Agent;
        spoken.message.creation_source = conn_contract::OrchestrationV2CreationSource::Provider;
        assert_eq!(f.session.start_turn(spoken).await.is_err(), joins);
        f.finish().await;
    }
}

/// A request that Codex announced and never took ends with its call. A compaction that follows is
/// nobody's spoken request, also when Codex announces the old one again.
#[tokio::test]
async fn realtime_handoff_once_forgets_a_request_with_its_call() {
    let script = script_with("null", &[], REALTIME);
    let mut f = Fixture::open("hints", &script, Duration::from_secs(1)).await;
    let up = f.session.start_call(call(&f, 1, "hints")).await.unwrap();
    f.session.stop_call(1).await;
    end(up).await;
    f.session
        .start_turn(turn(&f.thread, 1, "/compact"))
        .await
        .unwrap();
    let events = f.until_terminal().await;
    let asked = |event: &Value| event["type"] == "continuation.requested";
    assert!(!events.iter().any(asked));
    assert_eq!(events.last().unwrap()["status"], "completed");
    let compactions = events.iter().filter(|event| {
        event["turnItem"]["type"] == "compaction" && event["turnItem"]["status"] == "completed"
    });
    assert_eq!(compactions.count(), 1);
    f.finish().await;
}

/// A compaction cannot join a spoken request, so it waits until that one ended.
#[tokio::test]
async fn realtime_handoff_once_lets_a_compaction_wait() {
    let script = script_with("null", &[], REALTIME);
    let mut f = Fixture::open("compact", &script, Duration::from_secs(1)).await;
    let up = f.session.start_call(call(&f, 1, "asks")).await.unwrap();
    f.session.stop_call(1).await;
    end(up).await;
    let ends = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(count(&f, "thread/compact/start"), 0);
        f.session.refuse_voice_turn("vt1".into()).await;
    };
    let compact = f.session.start_turn(turn(&f.thread, 1, "/compact"));
    let (started, ()) = tokio::join!(compact, ends);
    started.unwrap();
    let events = f.until_terminal().await;
    assert_eq!(events.last().unwrap()["status"], "completed");
    assert_eq!(count(&f, "thread/compact/start"), 1);
    f.finish().await;
}

/// The steer of a spoken request stays one when the turn ends before Codex refuses it.
#[tokio::test]
async fn realtime_handoff_once_keeps_a_late_steers_refusal_private() {
    let script = script_with("null", &[], REALTIME);
    let mut f = Fixture::open("steer", &script, Duration::from_secs(1)).await;
    let up = f.session.start_call(call(&f, 1, "asks")).await.unwrap();
    f.session.stop_call(1).await;
    end(up).await;
    let mut spoken = turn(&f.thread, 1, "Spoken request");
    spoken.message.message_id = conn_provider::realtime::turn_message_id("vt1")
        .as_str()
        .into();
    spoken.message.created_by = conn_contract::OrchestrationV2Actor::Agent;
    spoken.message.creation_source = conn_contract::OrchestrationV2CreationSource::Provider;
    f.session.start_turn(spoken).await.unwrap();
    let steer = conn_provider::SteerInput {
        thread_id: "t1".into(),
        run_id: "r1".into(),
        provider_thread: f.thread.clone(),
        provider_turn_id: ids::provider_turn_id(DRIVER, "vt1").as_str().into(),
        message: conn_provider::TurnMessage::user("steer".into(), "too late".into(), vec![]),
        model_selection: None,
        app_context: vec![],
    };
    let shown = f.session.steer_turn(steer).await.unwrap_err().to_string();
    for leak in ["synthetic", "v=0", "candidate"] {
        assert!(!shown.contains(leak), "{shown}");
    }
    let events = f.until_terminal().await;
    assert_eq!(events.last().unwrap()["status"], "completed");
    f.finish().await;
}

/// One call on the session's own native thread, from its v3 offer to its one stop, and what
/// ends it early. After each end a new call and a new turn work.
#[tokio::test]
async fn realtime_owner_lifetime_holds_one_native_call() {
    tokio::time::timeout(Duration::from_secs(45), holds_one_native_call())
        .await
        .expect("no call or stop hangs");
}

async fn holds_one_native_call() {
    use conn_provider::realtime::{CallEnd, CallFailure};
    let mut f = Fixture::open(
        "realtime",
        &script_with("null", &[], REALTIME),
        Duration::from_secs(1),
    )
    .await;

    // The answer may come after the start's reply or before it.
    let first = f.session.start_call(call(&f, 1, "after")).await.unwrap();
    assert!(first.answer.expose().contains("s=answer-after"));
    let shown = format!("{first:?} {:?}", call(&f, 1, "after"));
    assert!(!shown.contains("synthetic-pwd"), "{shown}");
    let frames = all_frames(&f);
    let start = frames
        .iter()
        .find(|frame| frame["method"] == "thread/realtime/start")
        .unwrap();
    assert_eq!(
        start["params"],
        json!({
            "threadId": "th1", "version": "v3", "outputModality": "audio",
            "transport": {"type": "webrtc", "sdp": offer("after").expose()},
        })
    );

    // One call at a time, and no turn beside it.
    let second = f.session.start_call(call(&f, 2, "after")).await;
    assert_eq!(second.unwrap_err(), CallFailure::Busy);
    assert!(
        f.session
            .start_turn(turn(&f.thread, 1, "hi"))
            .await
            .is_err()
    );
    // A stop for another call, such as the refused one, changes nothing.
    f.session.stop_call(2).await;
    assert_eq!(count(&f, "thread/realtime/stop"), 0);
    // Repeated stops share the one that goes out: a second would leave a stray `closed`.
    tokio::join!(f.session.stop_call(1), f.session.stop_call(1));
    f.session.stop_call(1).await;
    assert_eq!(end(first).await, CallEnd::Stopped);
    assert_eq!(count(&f, "thread/realtime/stop"), 1);
    assert_eq!(count(&f, "turn/start"), 0);

    let before = f.session.start_call(call(&f, 3, "before")).await.unwrap();
    assert!(before.answer.expose().contains("s=answer-before"));
    f.session.stop_call(1).await;
    f.session.stop_call(3).await;
    assert_eq!(end(before).await, CallEnd::Stopped);

    // Codex hangs up, or reports an error on a running call, which only a stop then ends.
    let remote = f.session.start_call(call(&f, 4, "hangs up")).await.unwrap();
    assert_eq!(end(remote).await, CallEnd::Closed);
    assert_eq!(count(&f, "thread/realtime/stop"), 2);
    let later = f
        .session
        .start_call(call(&f, 5, "breaks later"))
        .await
        .unwrap();
    assert_eq!(end(later).await, CallEnd::Failed);
    assert_eq!(count(&f, "thread/realtime/stop"), 3);

    // What fails before an answer leaves nothing behind.
    for (id, kind, failure, stops) in [
        (6, "broken", CallFailure::Failed, 4),
        (7, "unknown", CallFailure::Unsupported, 4),
        (8, "huge", CallFailure::Failed, 5),
        (9, "silent", CallFailure::TimedOut, 6),
    ] {
        let refused = f.session.start_call(call(&f, id, kind)).await;
        assert_eq!(refused.unwrap_err(), failure, "{kind}");
        assert_eq!(count(&f, "thread/realtime/stop"), stops, "{kind}");
    }

    // A stop during the setup reaches Codex after the start.
    let (starting, ()) = tokio::join!(f.session.start_call(call(&f, 10, "silent")), async {
        // The refused second call never reached Codex.
        while count(&f, "thread/realtime/start") < 9 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        f.session.stop_call(10).await;
    });
    assert_eq!(starting.unwrap_err(), CallFailure::Stopped);
    assert_eq!(count(&f, "thread/realtime/stop"), 7);

    // So does one whose start Codex has not even acknowledged, without waiting for it.
    let begun = tokio::time::Instant::now();
    let (starting, ()) = tokio::join!(f.session.start_call(call(&f, 12, "mute")), async {
        while count(&f, "thread/realtime/start") < 10 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        f.session.stop_call(12).await;
    });
    assert_eq!(starting.unwrap_err(), CallFailure::Stopped);
    assert!(begun.elapsed() < Duration::from_secs(2));
    assert_eq!(count(&f, "thread/realtime/stop"), 8);

    // Text works on the thread as before, and a running turn keeps a call out.
    f.session
        .start_turn(turn(&f.thread, 1, "hello"))
        .await
        .unwrap();
    let events = f.until_terminal().await;
    assert!(!format!("{events:?}").contains("synthetic-"), "{events:?}");
    f.session
        .start_turn(turn(&f.thread, 2, "hold"))
        .await
        .unwrap();
    let busy = f.session.start_call(call(&f, 11, "after")).await;
    assert_eq!(busy.unwrap_err(), CallFailure::Busy);
    assert_eq!(count(&f, "thread/realtime/start"), 10);
    f.finish().await;
}

/// A lost process frees the thread, and the next call loads it again.
#[tokio::test]
async fn realtime_owner_lifetime_survives_a_lost_process() {
    tokio::time::timeout(Duration::from_secs(45), survives_a_lost_process())
        .await
        .expect("no call or stop hangs");
}

async fn survives_a_lost_process() {
    use conn_provider::realtime::CallEnd;
    let f = Fixture::open(
        "realtime-lost",
        &script_with("null", &[], REALTIME),
        Duration::from_secs(1),
    )
    .await;
    let lost = f.session.start_call(call(&f, 3, "crash")).await.unwrap();
    assert_eq!(end(lost).await, CallEnd::Lost);
    let again = f.session.start_call(call(&f, 4, "after")).await.unwrap();
    let frames = all_frames(&f);
    let last = |method: &str| {
        frames
            .iter()
            .rposition(|frame| frame["method"] == method)
            .unwrap()
    };
    assert_eq!(frames[last("thread/resume")]["params"]["threadId"], "th1");
    assert!(last("thread/resume") < last("thread/realtime/start"));

    // Closing the session ends its call.
    f.session.close().await;
    assert_eq!(end(again).await, CallEnd::Lost);
    f.finish().await;
}

fn realtime_starts(f: &Fixture, native: &str) -> usize {
    all_frames(f)
        .iter()
        .filter(|frame| {
            frame["method"] == "thread/realtime/start" && frame["params"]["threadId"] == native
        })
        .count()
}

/// A call given up while the thread still loads is never sent, and the thread is free at once.
#[tokio::test]
async fn realtime_owner_lifetime_sends_no_offer_after_a_stop() {
    use conn_provider::realtime::{CallEnd, CallFailure};
    tokio::time::timeout(Duration::from_secs(45), async {
        let f = Fixture::open(
            "realtime-loading",
            &script_with("null", &[], REALTIME),
            Duration::from_secs(1),
        )
        .await;
        let lost = f.session.start_call(call(&f, 1, "crash")).await.unwrap();
        assert_eq!(end(lost).await, CallEnd::Lost);
        let hold = f.dir.join("codex.hold");
        std::fs::write(&hold, "").unwrap();
        let (starting, ()) = tokio::join!(f.session.start_call(call(&f, 2, "after")), async {
            while count(&f, "thread/resume") == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            f.session.stop_call(2).await;
            std::fs::remove_file(&hold).unwrap();
        });
        assert_eq!(starting.unwrap_err(), CallFailure::Stopped);
        let next = f.session.start_call(call(&f, 3, "before")).await.unwrap();
        assert!(next.answer.expose().contains("s=answer-before"));
        assert_eq!(
            realtime_starts(&f, "th1"),
            2,
            "the stopped call was not sent"
        );
        f.session.stop_call(3).await;
        assert_eq!(end(next).await, CallEnd::Stopped);
        f.finish().await;
    })
    .await
    .expect("no call or stop hangs");
}

/// Codex falls behind with a call's frames, all of them or those of its end, past the stop's
/// wait. The next owner on the thread, on the same session or on one opened since, gets its
/// own answer and end only. Another thread on the process is not disturbed.
#[tokio::test]
async fn realtime_owner_lifetime_keeps_a_late_call_from_the_next_owner() {
    tokio::time::timeout(Duration::from_secs(50), async {
        tokio::join!(
            Box::pin(late_frames("late", false)),
            Box::pin(late_frames("late", true)),
            Box::pin(late_frames("deaf", false)),
            Box::pin(late_frames("stubborn", false)),
            Box::pin(late_frames("unload", false)),
        );
    })
    .await
    .expect("no call or stop hangs");
}

async fn late_frames(kind: &str, reopen: bool) {
    use conn_provider::realtime::{CallEnd, CallFailure};
    let mut f = Fixture::open(
        "realtime-behind",
        &script_with("null", &[], REALTIME),
        Duration::from_secs(1),
    )
    .await;
    let other = f.second_session().await;
    let other_thread = other
        .ensure_thread(EnsureThreadInput {
            thread_id: "t2".into(),
            title: None,
            model_selection: selection(),
            runtime_policy: policy(),
            existing_provider_thread: None,
        })
        .await
        .unwrap();
    let mut elsewhere = call(&f, 100, "after");
    elsewhere.provider_thread = other_thread;
    let mut elsewhere = other.start_call(elsewhere).await.unwrap();

    let (first, ()) = tokio::join!(f.session.start_call(call(&f, 1, kind)), async {
        while realtime_starts(&f, "th1") == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if kind != "deaf" {
            f.session.stop_call(1).await;
        }
    });
    match first {
        Ok(first) => {
            f.session.stop_call(1).await;
            assert_eq!(end(first).await, CallEnd::Stopped);
        }
        Err(failure) => assert_eq!(failure, CallFailure::Stopped),
    }
    if reopen {
        f.session.close().await;
        f.session = open_session(&f.provider, "s3").await.session;
    }

    // A call that still waits for the old one's end can be given up without a trace.
    let (waiting, ()) = tokio::join!(f.session.start_call(call(&f, 2, "after")), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        f.session.stop_call(2).await;
    });
    assert_eq!(waiting.unwrap_err(), CallFailure::Stopped, "{kind}");

    let go = f.dir.join("codex.go");
    let (next, ()) = tokio::join!(f.session.start_call(call(&f, 3, "after")), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        std::fs::write(&go, "").unwrap();
    });
    let mut next = next.unwrap();
    assert!(
        next.answer.expose().contains("s=answer-after"),
        "{kind}: the old call answers the new one"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        next.ended.try_recv().is_err(),
        "{kind}: the new call goes on"
    );
    f.session.stop_call(3).await;
    assert_eq!(end(next).await, CallEnd::Stopped);
    assert_eq!(realtime_starts(&f, "th1"), 2, "{kind}: call 2 was not sent");
    let loaded = usize::from(reopen || kind == "unload");
    assert_eq!(loads(&f), loaded, "{kind}");

    let again = f.session.start_call(call(&f, 4, "before")).await.unwrap();
    assert!(again.answer.expose().contains("s=answer-before"));
    f.session.stop_call(4).await;
    assert_eq!(end(again).await, CallEnd::Stopped);
    assert!(
        elsewhere.ended.try_recv().is_err(),
        "the other thread's call"
    );
    other.stop_call(100).await;
    assert_eq!(end(elsewhere).await, CallEnd::Stopped);
    other.close().await;
    f.finish().await;
}

/// Codex refuses a stop and its process ends. The stop is not tried on the next process, where
/// the thread's next call runs.
#[tokio::test]
async fn realtime_owner_lifetime_keeps_a_stop_on_its_own_process() {
    use conn_provider::realtime::CallEnd;
    tokio::time::timeout(Duration::from_secs(45), async {
        let f = Fixture::open(
            "realtime-doomed",
            &script_with("null", &[], REALTIME),
            Duration::from_secs(1),
        )
        .await;
        let doomed = f.session.start_call(call(&f, 1, "doomed")).await.unwrap();
        f.session.stop_call(1).await;
        assert_eq!(end(doomed).await, CallEnd::Stopped);
        let mut next = f.session.start_call(call(&f, 2, "after")).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(next.ended.try_recv().is_err(), "the next call goes on");
        assert_eq!(count(&f, "thread/realtime/stop"), 1);
        f.session.stop_call(2).await;
        assert_eq!(end(next).await, CallEnd::Stopped);
        f.finish().await;
    })
    .await
    .expect("no call or stop hangs");
}

/// Codex reads nothing for now and its input is full. A call given up while its offer waits for
/// room is withdrawn: its owner is free at once, and Codex hears neither offer nor stop.
#[tokio::test]
async fn realtime_owner_lifetime_withdraws_an_offer_that_waits_for_room() {
    use conn_provider::realtime::{CallEnd, CallFailure};
    tokio::time::timeout(Duration::from_secs(45), async {
        let f = Fixture::open(
            "realtime-full",
            &script_with("null", &[], REALTIME),
            Duration::from_secs(1),
        )
        .await;
        let hold = f.dir.join("codex.hold");
        std::fs::write(&hold, "").unwrap();
        let server = Arc::clone(&f.provider.server);
        let mut waiting = vec![
            server
                .send("thread/resume", json!({"threadId": "th1"}))
                .await
                .unwrap(),
        ];
        let filler = json!({"filler": "x".repeat(60_000)});
        while let Ok(sent) = tokio::time::timeout(
            Duration::from_millis(200),
            server.send("test/fill", filler.clone()),
        )
        .await
        {
            waiting.push(sent.unwrap());
        }
        let mut freed = Duration::MAX;
        let (starting, ()) = tokio::join!(f.session.start_call(call(&f, 1, "after")), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let begun = tokio::time::Instant::now();
            f.session.stop_call(1).await;
            freed = begun.elapsed();
        });
        std::fs::remove_file(&hold).unwrap();
        assert_eq!(starting.unwrap_err(), CallFailure::Stopped);
        // The answer to this comes once Codex read all that was waiting.
        server.request("config/read", json!({})).await.unwrap();
        assert_eq!(realtime_starts(&f, "th1"), 0, "Codex hears no offer");
        let next = f.session.start_call(call(&f, 2, "before")).await.unwrap();
        assert!(next.answer.expose().contains("s=answer-before"));
        assert_eq!(
            realtime_starts(&f, "th1"),
            1,
            "the first offer was withdrawn"
        );
        assert_eq!(count(&f, "thread/realtime/stop"), 0);
        assert!(freed < Duration::from_secs(1), "{freed:?}");
        f.session.stop_call(2).await;
        assert_eq!(end(next).await, CallEnd::Stopped);
        f.finish().await;
    })
    .await
    .expect("no call or stop hangs");
}

fn said(
    role: conn_provider::realtime::CallRole,
    text: &str,
) -> conn_provider::realtime::CallMessage {
    conn_provider::realtime::CallMessage {
        role,
        text: text.to_owned(),
    }
}

/// The `initialItems` of every start Codex got, as `(role, text)`.
fn seeds(dir: &Path) -> Vec<Vec<(String, String)>> {
    let log = std::fs::read_to_string(dir.join("codex.stdin")).unwrap();
    let frames = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap());
    frames
        .filter(|frame| frame["method"] == "thread/realtime/start")
        .map(|frame| {
            let items = frame["params"]["initialItems"].as_array().cloned();
            let items = items.unwrap_or_default();
            items
                .iter()
                .map(|item| {
                    assert_eq!(item.as_object().unwrap().len(), 2, "only role and text");
                    let text = |key: &str| item[key].as_str().unwrap().to_owned();
                    (text("role"), text("text"))
                })
                .collect()
        })
        .collect()
}

/// A call starts from the thread's stored messages, and from no more than Codex takes.
#[tokio::test]
async fn realtime_initial_items() {
    tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(
            Box::pin(initial_items_fit_the_ceilings()),
            Box::pin(initial_items_come_from_the_visible_conversation()),
        );
    })
    .await
    .expect("no call hangs");
}

async fn initial_items_fit_the_ceilings() {
    use conn_provider::realtime::{
        CallMessage,
        CallRole::{Assistant, User},
    };
    let f = Fixture::open(
        "realtime-seeds",
        &script_with("null", &[], REALTIME),
        Duration::from_secs(1),
    )
    .await;
    let mut id = 0;
    let mut start = async |history: Vec<CallMessage>| {
        id += 1;
        let mut input = call(&f, id, "after");
        assert!(!format!("{:?}", said(User, "synthetic-words")).contains("synthetic"));
        input.history = history;
        let started = f.session.start_call(input).await.unwrap();
        f.session.stop_call(id).await;
        assert_eq!(
            end(started).await,
            conn_provider::realtime::CallEnd::Stopped
        );
        let items = seeds(&f.dir).pop().unwrap();
        // As Codex counts them, which refuses a start over either limit.
        let tokens: usize = items.iter().map(|(_, text)| text.len().div_ceil(4)).sum();
        assert!(items.len() <= 128, "{} items", items.len());
        assert!(tokens <= 8_192, "{tokens} tokens");
        (items, tokens)
    };
    let item = |role: &str, text: &str| (role.to_owned(), text.to_owned());

    // Nothing said, or nothing but blanks: the field is left out.
    assert_eq!(start(vec![]).await.0, []);
    assert_eq!(start(vec![said(User, " \n")]).await.0, []);
    let frames = all_frames(&f);
    let mut starts = frames
        .iter()
        .filter(|frame| frame["method"] == "thread/realtime/start");
    assert!(starts.all(|frame| frame["params"].get("initialItems").is_none()));

    // The newest 128, oldest first.
    let many: Vec<_> = (0..300)
        .map(|n| said(if n % 2 == 0 { User } else { Assistant }, &format!("m{n}")))
        .collect();
    let (items, _) = start(many).await;
    let texts: Vec<_> = items.iter().map(|(_, text)| text.clone()).collect();
    let newest: Vec<_> = (172..300).map(|n| format!("m{n}")).collect();
    assert_eq!(texts, newest);
    assert_eq!(items[0].0, "user");
    assert_eq!(items[127].0, "assistant");

    // The question stays, however many answers follow it.
    let mut answers = vec![said(User, "older"), said(User, "question")];
    answers.extend((0..200).map(|n| said(Assistant, &format!("a{n}"))));
    let (items, _) = start(answers).await;
    assert_eq!(items.len(), 128);
    assert_eq!(items[0], item("user", "question"));
    assert_eq!(items[127], item("assistant", "a199"));

    // Exactly at the token limit nothing is cut: 128 items round up to 64 tokens each.
    let even: Vec<_> = (0..128)
        .map(|n| said(if n % 2 == 0 { User } else { Assistant }, &"x".repeat(253)))
        .collect();
    let (items, tokens) = start(even).await;
    assert_eq!((items.len(), tokens), (128, 8_192));
    assert!(items.iter().all(|(_, text)| text.len() == 253));

    // Long text of more than one byte a character is cut between characters, and what does
    // not fit is the oldest.
    let (items, tokens) = start(vec![
        said(User, "gone"),
        said(Assistant, &"漢".repeat(20_000)),
        said(User, "short question"),
        said(Assistant, "short answer 😀"),
    ])
    .await;
    assert_eq!(items.len(), 3);
    assert!(items[0].1.starts_with("漢漢") && items[0].1.ends_with("漢…"));
    assert_eq!(items[1], item("user", "short question"));
    assert_eq!(items[2], item("assistant", "short answer 😀"));
    assert!(tokens > 8_180, "{tokens} tokens use the room there is");

    // The last exchange alone is over the limit: a short side stays whole, two long ones share.
    let (items, _) = start(vec![
        said(User, "gone"),
        said(User, "why?"),
        said(Assistant, &"😀".repeat(30_000)),
    ])
    .await;
    assert_eq!(items.len(), 2);
    assert_eq!(items[0], item("user", "why?"));
    assert!(items[1].1.ends_with("😀…"));
    let (items, _) = start(vec![
        said(User, &"é".repeat(30_000)),
        said(Assistant, &"b".repeat(60_000)),
    ])
    .await;
    let sizes: Vec<_> = items
        .iter()
        .map(|(_, text)| text.len().div_ceil(4))
        .collect();
    assert_eq!(sizes, [4_096, 4_096]);

    // Secrets go before the text is measured or cut.
    let secret = format!("sk-{}", "s".repeat(40_000));
    let (items, _) = start(vec![
        said(User, "api_key=synthetic-key Bearer synthetic-bearer"),
        said(
            Assistant,
            &format!("https://user:synthetic-pass@example.invalid/a?b=synthetic {secret}"),
        ),
    ])
    .await;
    assert_eq!(
        items,
        [
            item("user", "api_key=[REDACTED] Bearer [REDACTED]"),
            item("assistant", "https://example.invalid/a [REDACTED]"),
        ]
    );
    f.finish().await;
}

/// Answers each turn with reasoning, a command and a message, all numbered.
const TALKS: &str = r#"    *'"method":"turn/start"'*)
      th=$(printf '%s' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
      k=$((${k:-0} + 1))
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"tu$k\",\"startedAt\":null}}}"
      done_item() { emit "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"$th\",\"turnId\":\"tu$k\",\"item\":{\"id\":\"$1$k\",$2}}}"; }
      done_item r '"type":"reasoning","summary":["HIDDEN reasoning"],"content":[]'
      done_item c '"type":"commandExecution","command":"HIDDEN command","cwd":"/tmp","status":"completed","commandActions":[],"aggregatedOutput":"HIDDEN output","exitCode":0'
      done_item a "\"type\":\"agentMessage\",\"text\":\"answer $k on $th, token=synthetic-token\""
      emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"$th\",\"turn\":{\"id\":\"tu$k\",\"status\":\"completed\",\"completedAt\":3}}}" ;;
"#;

async fn initial_items_come_from_the_visible_conversation() {
    use conn_engine::{Engine, EngineConfig, ProjectConfig, SqliteEngine};
    use conn_engine::{StartVoiceCall, VoiceCallEvent, VoiceCallRefusal};
    let dir = std::env::temp_dir().join(format!("conn-codex-seeds-{}", conn_support::uuid_v4()));
    let root = dir.join("project").to_string_lossy().into_owned();
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(dir.join("shot.png"), [1, 2, 3]).unwrap();
    let binary = dir.join("codex");
    let script = script_with("null", &[], &format!("{TALKS}{REALTIME}"));
    conn_support::test_util::executable(&binary, &script).unwrap();
    let mut config = EngineConfig::new(dir.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "P".into(),
        workspace_root: root.clone(),
    }];
    config.providers = vec![Arc::new(CodexProvider::new(
        "codex".into(),
        CodexConfig {
            binary,
            home_path: Some(dir.clone()),
            attachments_dir: Some(dir.clone()),
            status_probe: false,
            model_manifest: conn_provider::testing::hub_catalog("codex", "gpt-6-luna"),
            ..CodexConfig::default()
        },
    ))];
    config.inherited_credentials = vec!["instance.synthetic-inherited".into()];
    let engine = SqliteEngine::open(config).unwrap();
    let send = async |command: Value| {
        let accepted = engine.dispatch(from_json(command).unwrap()).await;
        accepted.expect("accepted");
    };
    let view = async |thread: &str| {
        let view = engine.get_thread_projection(thread.into()).await.unwrap();
        to_json(&view)
    };
    let runs = std::cell::Cell::new(0);
    let message = async |thread: &str, text: &str, extra: Value| {
        runs.set(runs.get() + 1);
        let id = format!("m{}", runs.get());
        let mut command = json!({
            "type": "message.dispatch", "commandId": format!("send-{id}"), "threadId": thread,
            "messageId": id, "text": text, "attachments": [],
            "dispatchMode": {"type": "start_immediately"},
            "createdBy": "user", "creationSource": "web",
        });
        for (key, value) in extra.as_object().unwrap() {
            command[key] = value.clone();
        }
        send(command).await;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let view = view(thread).await;
                let run = view["runs"].as_array().unwrap().last().cloned().unwrap();
                if run["status"] == "completed" && run["userMessageId"] == id.as_str() {
                    return;
                }
                assert_ne!(run["status"], "failed", "{}", view["turnItems"]);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the turn completes");
    };
    for thread in ["t1", "t2"] {
        send(json!({
            "type": "thread.create", "commandId": format!("create-{thread}"), "threadId": thread,
            "projectId": SqliteEngine::project_id_for(&root), "title": "T",
            "modelSelection": {"instanceId": "codex", "model": "gpt-6-luna"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null, "createdBy": "user", "creationSource": "web",
        }))
        .await;
    }
    message("t1", "first question", json!({})).await;
    message("t2", "HIDDEN other thread", json!({})).await;
    message(
        "t1",
        "look, Bearer synthetic-bearer and instance.synthetic-inherited",
        json!({
            "attachments": [{"type": "image", "id": "shot", "name": "HIDDEN.png",
                "mimeType": "image/png", "sizeBytes": 3}],
            "context": {"version": 1, "records": [{"version": 1, "contextId": "ctx_t",
                "kind": "terminal", "label": "HIDDEN label", "terminalId": "term-1",
                "terminalLabel": "Terminal 1", "lineStart": 1, "lineEnd": 1,
                "text": "HIDDEN context"}]},
        }),
    )
    .await;
    message(
        "t1",
        "HIDDEN instruction",
        json!({"createdBy": "agent", "creationSource": "server"}),
    )
    .await;

    let before = view("t1").await;
    let started = async |id: &str, kind: &str| {
        let mut events = engine.start_voice_call(StartVoiceCall {
            owner: 1,
            call_id: id.into(),
            thread_id: "t1".into(),
            offer: offer(kind),
        });
        let first = events.recv().await.unwrap();
        if matches!(first, Ok(VoiceCallEvent::Answer(_))) {
            engine.stop_voice_call(1, "t1", id).unwrap();
            while events.recv().await.is_some() {}
        }
        first
    };
    // Codex fails the first try. The next one starts from the same messages.
    let failed = started("c1", "broken").await;
    assert_eq!(failed.unwrap_err(), VoiceCallRefusal::Failed);
    started("c2", "after").await.expect("an answer");
    let seeds = seeds(&dir);
    let item = |role: &str, text: &str| (role.to_owned(), text.to_owned());
    let visible = vec![
        item("user", "first question"),
        item("assistant", "answer 1 on th1, token=[REDACTED]"),
        item("user", "look, Bearer [REDACTED] and [REDACTED]"),
        item("assistant", "answer 3 on th1, token=[REDACTED]"),
        item("assistant", "answer 4 on th1, token=[REDACTED]"),
    ];
    assert_eq!(seeds, [visible.clone(), visible]);
    let after = view("t1").await;
    for rows in ["messages", "turnItems", "runs"] {
        assert_eq!(before[rows], after[rows], "a call adds no {rows}");
    }
    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The speech events until `ended`, as `(turn item id, type, text)`.
fn speech(f: &mut Fixture) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    while let Ok(event) = f.events.try_recv() {
        let ProviderEvent::Speech { message, turn_item } = event else {
            continue;
        };
        let (message, item) = (to_json(&message), to_json(&turn_item));
        assert_eq!(message["text"], item["text"]);
        assert_eq!(message["id"], item["messageId"]);
        assert_eq!(item["threadId"], "t1");
        assert!(item["runId"].is_null() && message["runId"].is_null());
        let text = |key: &str| item[key].as_str().unwrap().to_owned();
        found.push((text("id"), text("type"), text("text")));
    }
    found
}

/// What the scripted `speaks` call number `n` says, with its repeats.
fn spoken(n: usize) -> Vec<(String, String, String)> {
    let segment = |id: &str, kind: &str, text: &str| {
        let session = format!("rt-th1-{n}");
        let id = ids::speech("turn-item", DRIVER, "th1", &session, id);
        (id, kind.to_owned(), text.to_owned())
    };
    let asked = segment("i1", "user_message", "Deploy with api_key=[REDACTED]");
    let last = segment("i3", "assistant_message", "Yes.");
    vec![
        asked.clone(),
        asked,
        segment("i2", "user_message", "Yes."),
        last.clone(),
        last,
        segment("i4", "assistant_message", "Yes."),
    ]
}

/// Everything said in a call is sent by the time the call has ended, also what Codex completes
/// only after the stop, or long after it. Nothing else of the call is, and the hang-up starts no
/// turn.
#[tokio::test]
async fn realtime_direct_tail_once() {
    tokio::time::timeout(Duration::from_secs(45), async {
        tokio::join!(
            Box::pin(sends_the_tail_before_the_end()),
            Box::pin(sends_a_slow_tail(After::Call)),
            Box::pin(sends_a_slow_tail(After::Turn)),
            Box::pin(sends_a_slow_tail(After::Close)),
            Box::pin(a_close_waits_for_its_own_slow_stop(true)),
            Box::pin(a_close_waits_for_its_own_slow_stop(false)),
        );
    })
    .await
    .expect("no call or stop hangs");
}

async fn sends_the_tail_before_the_end() {
    use conn_provider::realtime::CallEnd;
    let mut f = Fixture::open(
        "realtime-tail",
        &script_with("null", &[], REALTIME),
        Duration::from_secs(1),
    )
    .await;
    let first = f.session.start_call(call(&f, 1, "speaks")).await.unwrap();
    f.session.stop_call(1).await;
    assert_eq!(end(first).await, CallEnd::Stopped);
    assert_eq!(speech(&mut f), spoken(1));
    assert_eq!(count(&f, "turn/start"), 0, "a hang-up asks no model");
    assert_eq!(count(&f, "thread/inject_items"), 0, "Codex has it already");

    // The same item ids in the next call are other words.
    let second = f.session.start_call(call(&f, 2, "speaks")).await.unwrap();
    f.session.stop_call(2).await;
    assert_eq!(end(second).await, CallEnd::Stopped);
    assert_eq!(speech(&mut f), spoken(2));

    // The next text goes to the same native thread, which was not loaded again.
    f.session
        .start_turn(turn(&f.thread, 1, "go on"))
        .await
        .unwrap();
    f.until_terminal().await;
    let frames = all_frames(&f);
    let turns: Vec<_> = frames
        .iter()
        .filter(|frame| frame["method"] == "turn/start")
        .collect();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["params"]["threadId"], "th1");
    assert!(
        !turns[0].to_string().contains("Deploy"),
        "nothing is replayed"
    );
    assert_eq!(loads(&f), 0);

    // A close during a call sends the call's last words too.
    let third = f.session.start_call(call(&f, 3, "speaks")).await.unwrap();
    f.session.close().await;
    assert_eq!(speech(&mut f), spoken(3));
    assert_eq!(end(third).await, CallEnd::Lost);
    let _ = std::fs::remove_dir_all(&f.dir);
}

/// What comes after a call that Codex is slow to end.
#[derive(PartialEq)]
enum After {
    Call,
    Turn,
    Close,
}

/// Codex completes the last words only after the stop gave up on it. What comes next on the thread
/// waits for them.
async fn sends_a_slow_tail(after: After) {
    use conn_provider::realtime::{CallEnd, CallTail};
    let mut f = Fixture::open(
        "realtime-slow-tail",
        &script_with("null", &[], REALTIME),
        Duration::from_secs(1),
    )
    .await;
    let slow = f
        .session
        .start_call(call(&f, 1, "speaks slowly"))
        .await
        .unwrap();
    let mut tail = slow.tail.clone();
    f.session.stop_call(1).await;
    assert_eq!(end(slow).await, CallEnd::Stopped);
    assert_eq!(*tail.borrow_and_update(), CallTail::Open);
    assert_eq!(speech(&mut f), spoken(1)[..3]);
    let release = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(realtime_starts(&f, "th1"), 1);
        assert_eq!(count(&f, "turn/start"), 0);
        std::fs::write(f.dir.join("codex.go"), "").unwrap();
    };
    match after {
        After::Call => {
            let (next, ()) = tokio::join!(f.session.start_call(call(&f, 2, "after")), release);
            f.session.stop_call(2).await;
            assert_eq!(end(next.unwrap()).await, CallEnd::Stopped);
        }
        After::Turn => {
            let (started, ()) =
                tokio::join!(f.session.start_turn(turn(&f.thread, 1, "go on")), release);
            started.unwrap();
            assert_eq!(count(&f, "turn/start"), 1);
        }
        After::Close => drop(tokio::join!(f.session.close(), release)),
    }
    let closed = tail.wait_for(|tail| *tail == CallTail::Closed);
    closed.await.expect("the tail closes");
    assert_eq!(speech(&mut f), spoken(1)[3..]);
    f.finish().await;
}

/// The session's close is what stops the call, and Codex answers it late, or never.
async fn a_close_waits_for_its_own_slow_stop(comes: bool) {
    let mut f = Fixture::open(
        "realtime-slow-close",
        &script_with("null", &[], REALTIME),
        Duration::from_secs(1),
    )
    .await;
    let slow = f
        .session
        .start_call(call(&f, 1, "speaks slowly"))
        .await
        .unwrap();
    let closing = tokio::time::timeout(Duration::from_secs(10), f.session.close());
    let (closed, ()) = tokio::join!(closing, async {
        // Past the stop's own two seconds.
        tokio::time::sleep(Duration::from_millis(2_300)).await;
        if comes {
            std::fs::write(f.dir.join("codex.go"), "").unwrap();
        }
    });
    closed.expect("the close ends");
    assert_eq!(end(slow).await, conn_provider::realtime::CallEnd::Lost);
    let said = spoken(1);
    let sent = if comes { said.len() } else { 3 };
    assert_eq!(speech(&mut f), said[..sent]);
    let _ = std::fs::remove_dir_all(&f.dir);
}
