use super::*;
use conn_provider::ResumeThreadInput;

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
/// gets another start, in order. For `s=stubborn` Codex is behind as well and refuses the first
/// stop, so the call goes on. For `s=unload` it ends the call by unloading the thread. `s=doomed` refuses it and exits. `<script>.hold` keeps a
/// `thread/resume` waiting, and all input behind it.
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
      item() { say item/completed ",\"item\":{\"realtimeSessionId\":\"rt$rt\",\"id\":\"$1\",$2}"; }
      heard() { item "$1" "\"type\":\"transcriptSegment\",\"role\":\"$2\",\"text\":\"$3\""; }
      wrapped='"input":"<realtime_delegation>synthetic-wrapper</realtime_delegation>","input_item_id":"w","source_event_ids":[]'
      case "$line" in
        *'"method":"thread/realtime/stop"'*)
          if [ "${refuse:-0}" != 0 ]; then
            emit "{\"id\":$id,\"error\":{\"code\":-32603,\"message\":\"failed to stop realtime conversation: synthetic-secret\"}}"
            if [ "$refuse" = exit ]; then exit 1; fi
            refuse=0
            continue
          fi
          ok
          tail=1
          if [ "${talks:-0}" = 1 ]; then
            heard s5 assistant 'and he is thr'
            heard s2 assistant 'Your dog is Rex.'
            item saved "\"type\":\"sessionInputSaved\",\"reason\":\"sessionEnd\",$wrapped"
            closed
            heard s5 assistant 'and he is thr'
            talks=0
            continue
          fi
          if [ "${behind:-}" = "$th" ]; then
            (
              while [ ! -e "$0.go" ]; do sleep 0.02; done
              if [ "$missed" = unload ]; then
                emit "{\"method\":\"thread/closed\",\"params\":{\"threadId\":\"$th\"}}"
              else
                if [ "$missed" = all ]; then started; answer stale; fi
                if [ "$missed" = speech ]; then heard s1 user 'one more thing'; fi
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
          rt=$((${rt:-0} + 1))
          case "$line" in
            *'s=talks'*) talks=1; ok; started; answer talks
              heard s1 user 'What is my dog called?'
              heard s2 assistant 'Your dog is Rex.'
              say transcript/done ',"role":"assistant","text":"synthetic-done"'
              heard s1 user 'What is my dog called?'
              heard s3 user 'yes'
              heard blank user ' '
              item taken "\"type\":\"turnInputAccepted\",\"handoff_id\":\"h\",\"mode\":\"start\",\"turn_id\":\"x\",$wrapped"
              heard s4 user 'yes' ;;
            *'s=cut off'*) ok; started; answer cut; heard s1 user 'yes'; say closed ',"reason":"transport_closed"' ;;
            *'s=slow'*) behind=$th; missed=speech; ok; started; answer slow ;;
            *'s=before'*) started; answer before; ok ;;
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
      emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th1\"}}}" ;;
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
        history: Vec::new().into(),
    }
}

fn count(f: &Fixture, method: &str) -> usize {
    all_frames(f)
        .iter()
        .filter(|frame| frame["method"] == method)
        .count()
}

async fn end(call: conn_provider::realtime::StartedCall) -> conn_provider::realtime::CallEnd {
    tokio::time::timeout(Duration::from_secs(10), call.ended)
        .await
        .expect("the call ends")
        .expect("the end has a reason")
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
            "initialItems": [],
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
    let loads = usize::from(reopen || kind == "unload");
    assert_eq!(count(&f, "thread/resume"), loads, "{kind}");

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

/// What the events store: each message with its turn item, which must agree.
fn stored(events: &[Value]) -> Vec<(String, String)> {
    let (messages, items): (Vec<_>, Vec<_>) = events
        .iter()
        .partition(|event| event["type"] == "message.updated");
    assert_eq!(messages.len(), items.len(), "{events:?}");
    let mut ids = std::collections::HashSet::new();
    messages
        .iter()
        .zip(items)
        .map(|(message, item)| {
            let (message, item) = (&message["message"], &item["turnItem"]);
            assert!(ids.insert(message["id"].to_string()), "stored twice");
            assert!(ids.insert(item["id"].to_string()), "stored twice");
            assert_eq!(item["messageId"], message["id"]);
            assert_eq!(item["text"], message["text"]);
            assert_eq!(
                item["type"],
                format!("{}_message", message["role"].as_str().unwrap())
            );
            for row in [message, item] {
                assert_eq!(row["threadId"], "t1");
                assert_eq!(row["runId"], Value::Null);
                assert!(conn_provider::realtime::is_speech(
                    row["id"].as_str().unwrap()
                ));
            }
            (
                message["role"].as_str().unwrap().to_owned(),
                message["text"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// The events that are there already.
fn waiting(f: &mut Fixture) -> Vec<Value> {
    std::iter::from_fn(|| f.events.try_recv().ok())
        .map(|event| to_json(&event))
        .collect()
}

fn said(lines: &[(&str, &str)]) -> Vec<(String, String)> {
    lines
        .iter()
        .map(|(role, text)| ((*role).to_owned(), (*text).to_owned()))
        .collect()
}

/// What is said without a turn is stored once, by the time the call's end is told, and the
/// next typed turn goes on in the same native conversation. Codex keeps the tail for that turn
/// itself: hanging up asks no model and sends nothing again.
#[tokio::test]
async fn realtime_direct_tail_once() {
    tokio::time::timeout(Duration::from_secs(45), direct_tail_once())
        .await
        .expect("no call or stop hangs");
}

async fn direct_tail_once() {
    use conn_provider::realtime::CallEnd;
    let mut f = Fixture::open(
        "realtime-tail",
        &script_with("null", &[], REALTIME),
        Duration::from_secs(1),
    )
    .await;
    waiting(&mut f);
    let talk = f.session.start_call(call(&f, 1, "talks")).await.unwrap();
    f.session.stop_call(1).await;
    // Nothing is waited for here: the speech came before the end.
    let mut events = waiting(&mut f);
    assert_eq!(end(talk).await, CallEnd::Stopped);
    // The repeat behind `closed` adds nothing.
    f.session
        .start_turn(turn(&f.thread, 1, "and typed"))
        .await
        .unwrap();
    let (turn_events, late): (Vec<_>, Vec<_>) = f
        .until_terminal()
        .await
        .into_iter()
        .partition(|event| !event.to_string().contains(":voice:"));
    events.extend(late);
    assert_eq!(
        stored(&events),
        said(&[
            ("user", "What is my dog called?"),
            ("assistant", "Your dog is Rex."),
            ("user", "yes"),
            ("user", "yes"),
            ("assistant", "and he is thr"),
        ])
    );
    let shown = format!("{events:?}{turn_events:?}");
    for hidden in ["synthetic-wrapper", "synthetic-done", "synthetic-pwd"] {
        assert!(!shown.contains(hidden), "{hidden}");
    }
    // One turn, the typed one, on the thread that was loaded all along.
    let frames = all_frames(&f);
    let sent: Vec<&str> = frames
        .iter()
        .filter_map(|frame| frame["method"].as_str())
        .skip_while(|method| *method != "thread/realtime/start")
        .filter(|method| {
            !matches!(
                *method,
                "thread/goal/get" | "config/read" | "model/list" | "thread/name/set"
            )
        })
        .collect();
    assert_eq!(
        sent,
        [
            "thread/realtime/start",
            "thread/realtime/stop",
            "turn/start"
        ]
    );
    let typed = frames.iter().find(|f| f["method"] == "turn/start").unwrap();
    assert_eq!(typed["params"]["threadId"], "th1");
    assert!(!typed.to_string().contains("Rex"), "Codex has the tail");
    let start = frames
        .iter()
        .find(|frame| frame["method"] == "thread/realtime/start")
        .unwrap();
    assert!(
        start["params"]
            .get("flushTranscriptTailOnSessionEnd")
            .is_none(),
        "no turn is asked for at the end"
    );

    // Codex hangs up right behind the words. The next call may use the same item ids.
    let cut = f.session.start_call(call(&f, 2, "cut off")).await.unwrap();
    assert_eq!(end(cut).await, CallEnd::Closed);
    assert_eq!(stored(&waiting(&mut f)), said(&[("user", "yes")]));

    // Codex is behind: the owner is free first, and the words still arrive.
    let slow = f.session.start_call(call(&f, 3, "slow")).await.unwrap();
    f.session.stop_call(3).await;
    assert_eq!(end(slow).await, CallEnd::Stopped);
    assert!(waiting(&mut f).is_empty());
    std::fs::write(f.dir.join("codex.go"), "").unwrap();
    let mut late = Vec::new();
    while late.len() < 2 {
        let event = tokio::time::timeout(Duration::from_secs(5), f.events.recv());
        late.push(to_json(&event.await.expect("the words arrive").unwrap()));
    }
    assert_eq!(stored(&late), said(&[("user", "one more thing")]));

    // The session closes in the middle of a call.
    let open = f.session.start_call(call(&f, 4, "talks")).await.unwrap();
    f.session.close().await;
    assert_eq!(end(open).await, CallEnd::Lost);
    assert_eq!(stored(&waiting(&mut f)).len(), 5);
    f.finish().await;
}

/// Codex saves the last words before its `closed`. A typed turn waits for that, however the
/// call ends, also in a session opened since. Stop still ends the wait, which has a limit.
#[tokio::test]
async fn realtime_direct_tail_once_before_the_next_turn() {
    tokio::time::timeout(Duration::from_secs(45), async {
        tokio::join!(
            Box::pin(turn_waits("slow", false)),
            Box::pin(turn_waits("slow", true)),
            Box::pin(turn_waits("unload", false)),
        );
    })
    .await
    .expect("no turn or stop hangs");
}

async fn turn_waits(kind: &str, reopen: bool) {
    let mut f = Fixture::open(
        "realtime-next",
        &script_with("null", &[], REALTIME),
        Duration::from_secs(1),
    )
    .await;
    // Keeps the process when the first session closes.
    let other = f.second_session().await;
    waiting(&mut f);
    let (first, ()) = tokio::join!(f.session.start_call(call(&f, 1, kind)), async {
        while realtime_starts(&f, "th1") == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if kind == "unload" {
            f.session.stop_call(1).await;
        }
    });
    f.session.stop_call(1).await;
    drop(first);
    if reopen {
        f.session.close().await;
        let OpenedSession {
            session, events, ..
        } = open_session(&f.provider, "s3").await;
        (f.session, f.events) = (session, events);
    }

    // Stop takes back a turn that waits.
    let stopped = turn(&f.thread, 1, "stopped");
    let abandon = AbandonTurnStartInput {
        thread_id: stopped.thread_id.clone(),
        run_id: stopped.run_id.clone(),
    };
    let begun = tokio::time::Instant::now();
    let (refused, ()) = tokio::join!(f.session.start_turn(stopped), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        f.session.abandon_turn_start(abandon).await;
    });
    assert!(refused.is_err());
    assert!(begun.elapsed() < Duration::from_secs(1), "{kind}");

    // Codex stays behind for longer than a turn waits (3 s here).
    let late = f.session.start_turn(turn(&f.thread, 2, "late")).await;
    let late = late.unwrap_err().to_string();
    assert!(late.contains("last voice call"), "{late}");

    let (started, ()) = tokio::join!(f.session.start_turn(turn(&f.thread, 3, "typed")), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(count(&f, "turn/start"), 0, "{kind}: a turn went ahead");
        std::fs::write(f.dir.join("codex.go"), "").unwrap();
    });
    started.unwrap();
    let speech: Vec<_> = f
        .until_terminal()
        .await
        .into_iter()
        .filter(|event| event.to_string().contains(":voice:"))
        .collect();
    let words: &[_] = if kind == "slow" {
        &[("user", "one more thing")]
    } else {
        &[]
    };
    assert_eq!(stored(&speech), said(words), "{kind}");
    assert_eq!(count(&f, "turn/start"), 1);
    assert_eq!(count(&f, "thread/realtime/stop"), 1);
    let loads = usize::from(reopen || kind == "unload");
    assert_eq!(count(&f, "thread/resume"), loads, "{kind}");
    other.close().await;
    f.finish().await;
}

/// A stored turn item of the thread `t1`, as the engine keeps it.
fn item(kind: &str, text: &str, more: Value) -> Value {
    let mut item = json!({
        "type": kind, "threadId": "t1", "runId": "run:t1:1", "status": "completed",
        "text": text, "createdBy": "user",
    });
    for (key, value) in more.as_object().unwrap() {
        item[key] = value.clone();
    }
    item
}

fn history(items: &[Value]) -> Vec<conn_provider::realtime::HistoryText> {
    items
        .iter()
        .filter_map(|item| conn_provider::realtime::HistoryText::of(item, "t1"))
        .collect()
}

/// A call starts from the newest visible messages, oldest first and within Codex's limits,
/// and leaves the thread's history as it was.
#[tokio::test]
async fn realtime_initial_items() {
    tokio::time::timeout(Duration::from_secs(45), initial_items())
        .await
        .expect("no call or stop hangs");
}

async fn initial_items() {
    use conn_provider::realtime::CallFailure;
    let mut f = Fixture::open(
        "realtime-seed",
        &script_with("null", &[], REALTIME),
        Duration::from_secs(1),
    )
    .await;
    waiting(&mut f);
    let plain = json!({});
    let mut mixed = vec![
        item("user_message", "first question", plain.clone()),
        item("reasoning", "hidden reasoning", plain.clone()),
        item(
            "command_execution",
            "hidden",
            json!({"input": "hidden", "output": "hidden"}),
        ),
        item("assistant_message", "first answer", plain.clone()),
        item("user_message", "hidden wake", json!({"createdBy": "agent"})),
        item(
            "user_message",
            "hidden notice",
            json!({"createdBy": "system"}),
        ),
        item(
            "user_message",
            "hidden compaction",
            json!({"idleCompaction": "onReturn"}),
        ),
        item(
            "user_message",
            "hidden script",
            json!({"workflowScript": true}),
        ),
        item(
            "user_message",
            "hidden draft",
            json!({"status": "cancelled"}),
        ),
        item(
            "assistant_message",
            "hidden child",
            json!({"threadId": "t2"}),
        ),
        item("assistant_message", " \n", plain.clone()),
        item("secret_request", "hidden", plain.clone()),
    ];
    mixed.push(item(
        "user_message",
        "use api_key=synthetic-secret please",
        json!({
            "attachments": [{"type": "image", "name": "hidden.png"}],
            "context": {"files": ["hidden"]},
        }),
    ));
    // Base64 of `demo:pw`, without the name of its header.
    mixed.push(item(
        "assistant_message",
        "a basic idea: set the header to Basic ZGVtbzpwdw== for basic auth",
        plain.clone(),
    ));
    mixed.push(item(
        "user_message",
        "or Basic ZGVtbzpwdw then",
        plain.clone(),
    ));
    // The key of a credential on the line behind a scheme.
    mixed.push(item(
        "assistant_message",
        "like tokenType: Bearer\r\n  accessToken: syntheticopaquevalue\r\nregion: west",
        plain.clone(),
    ));
    mixed.push(item(
        "user_message",
        "tokenType: Bearer\naccessToken: synthetic-secret\nregion: west",
        plain.clone(),
    ));
    // One `=` of padding in quotes on the next line, and a label with a note.
    mixed.push(item(
        "assistant_message",
        "accessToken:\n  \"eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHg=\"\r\ntype: Bearer\r\n  \"eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHg=\"\r\nok",
        plain.clone(),
    ));
    mixed.push(item(
        "user_message",
        "**Token**: synthetic-secret (staging)",
        plain.clone(),
    ));
    mixed.push(item("assistant_message", "last answer", plain.clone()));

    let mut seed = call(&f, 1, "broken");
    seed.history = history(&mixed).into();
    let shown = format!("{seed:?}");
    assert!(
        !shown.contains("answer") && !shown.contains("synthetic"),
        "{shown}"
    );
    // The first try fails and the second sends the same.
    let failed = f.session.start_call(seed.clone()).await;
    assert_eq!(failed.unwrap_err(), CallFailure::Failed);
    let retry = conn_provider::realtime::StartCallInput {
        call: 2,
        offer: offer("after"),
        ..seed
    };
    f.session.start_call(retry).await.unwrap();
    f.session.stop_call(2).await;
    let expected = json!([
        {"role": "user", "text": "first question"},
        {"role": "assistant", "text": "first answer"},
        {"role": "user", "text": "use api_key=[REDACTED] please"},
        {"role": "assistant",
         "text": "a basic idea: set the header to Basic [REDACTED] for basic auth"},
        {"role": "user", "text": "or Basic [REDACTED] then"},
        {"role": "assistant",
         "text": "like tokenType: Bearer\r\n  accessToken: [REDACTED]\r\nregion: west"},
        {"role": "user",
         "text": "tokenType: Bearer\naccessToken: [REDACTED]\nregion: west"},
        {"role": "assistant", "text": "accessToken:\n  \"[REDACTED]\"\r\ntype: Bearer\r\n  \"[REDACTED]\"\r\nok"},
        {"role": "user", "text": "**Token**: [REDACTED] (staging)"},
        {"role": "assistant", "text": "last answer"},
    ]);
    let frames = all_frames(&f);
    let seeds: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["method"] == "thread/realtime/start")
        .map(|frame| &frame["params"]["initialItems"])
        .collect();
    assert_eq!(seeds, [&expected, &expected]);
    let written = std::fs::read_to_string(f.dir.join("codex.stdin")).unwrap();
    for hidden in [
        "ZGVtbzpwdw",
        "synthetic-secret",
        "syntheticopaquevalue",
        "eHh4",
    ] {
        assert!(!written.contains(hidden), "Codex gets a credential");
    }
    assert_eq!(count(&f, "thread/inject_items"), 0);
    assert_eq!(count(&f, "turn/start"), 0);
    assert!(waiting(&mut f).is_empty(), "a seed is no message");

    // Every form of the shared matrix, in the first frame and in a retry's.
    let (matrix, hidden) = crate::replay_tests::matrix();
    let rows: Vec<Value> = matrix
        .iter()
        .enumerate()
        .map(|(at, (text, _))| {
            let kind = ["user_message", "assistant_message"][at % 2];
            item(kind, text, json!({}))
        })
        .collect();
    for (id, kind) in [(3, "broken"), (4, "after")] {
        let mut seed = call(&f, id, kind);
        // The newest 128, which is what Codex takes, and then the ones before.
        for rows in rows.rchunks(100) {
            seed.history = history(rows).into();
            let started = f.session.start_call(seed.clone()).await;
            assert_eq!(started.is_ok(), kind == "after");
            f.session.stop_call(id).await;
        }
    }
    let mut sent: Vec<Value> = all_frames(&f)
        .iter()
        .filter(|frame| frame["method"] == "thread/realtime/start")
        .skip(2)
        .map(|frame| frame["params"]["initialItems"].clone())
        .collect();
    let retried = sent.split_off(sent.len() / 2);
    assert_eq!(sent, retried);
    sent.reverse();
    let sent = sent.iter().flat_map(|items| items.as_array().unwrap());
    let texts: Vec<&str> = sent.map(|item| item["text"].as_str().unwrap()).collect();
    let shown: Vec<&str> = matrix.iter().map(|(_, shown)| shown.as_str()).collect();
    assert_eq!(texts, shown);
    // The offers hold a synthetic password of their own.
    let written = json!([texts, retried]).to_string();
    for hidden in &hidden {
        assert!(!written.contains(hidden), "Codex gets a credential");
    }

    let long = "é😀x".repeat(20_000);
    let turns = |n: usize, text: &str| -> Vec<Value> {
        (0..n)
            .map(|i| {
                let kind = ["user_message", "assistant_message"][i % 2];
                item(kind, &format!("{i} {text}"), json!({}))
            })
            .collect()
    };
    let with = |mut older: Vec<Value>, last: [(&str, &str); 2]| {
        older.extend(last.map(|(kind, text)| item(kind, text, json!({}))));
        older
    };
    let (user, assistant) = ("user_message", "assistant_message");
    let cases = [
        ("empty", vec![], 0),
        ("one side", vec![item(user, &long, json!({}))], 1),
        ("many", turns(300, "short"), 128),
        // 8,192 tokens hold 32 of 256, and 31 of 257.
        ("exact", turns(300, &"y".repeat(1_020)), 32),
        ("one over", turns(300, &"y".repeat(1_021)), 31),
        (
            "both long",
            with(
                turns(4, &"a".repeat(200)),
                [(user, &long), (assistant, &long)],
            ),
            2,
        ),
        (
            "long question",
            with(
                turns(4, &"a".repeat(200)),
                [(user, &long), (assistant, "ok")],
            ),
            2,
        ),
        (
            "long older one",
            with(
                vec![
                    item(user, "older", json!({})),
                    item(assistant, &long, json!({})),
                ],
                [(user, "why?"), (assistant, "because")],
            ),
            2,
        ),
    ];
    for (at, (name, items, expected)) in cases.into_iter().enumerate() {
        let mut input = call(&f, 10 + at as u64, "after");
        input.history = history(&items).into();
        let id = input.call;
        f.session.start_call(input).await.unwrap();
        f.session.stop_call(id).await;
        let frames = all_frames(&f);
        let start = frames
            .iter()
            .rfind(|frame| frame["method"] == "thread/realtime/start")
            .unwrap();
        let sent = start["params"]["initialItems"].as_array().unwrap();
        assert_eq!(sent.len(), expected, "{name}");
        let tokens: usize = sent
            .iter()
            .map(|item| item["text"].as_str().unwrap().len().div_ceil(4))
            .sum();
        assert!(tokens <= 8_192, "{name}: {tokens} tokens");
        // The newest messages, in order. A shortened one keeps its start and its end.
        let mut newest = items.iter().skip(items.len() - expected);
        for item in sent {
            let source = newest.next().unwrap();
            assert_eq!(item.as_object().unwrap().len(), 2);
            let role = source["type"].as_str().unwrap().strip_suffix("_message");
            assert_eq!(item["role"].as_str(), role, "{name}");
            let (text, whole) = (
                item["text"].as_str().unwrap(),
                source["text"].as_str().unwrap(),
            );
            if whole.len() < 4 * 4_096 {
                assert_eq!(text, whole, "{name}");
            } else {
                let (start, end) = text.split_once("\n[…]\n").expect("a shortened text");
                assert!(!start.is_empty() && whole.starts_with(start), "{name}");
                assert!(!end.is_empty() && whole.ends_with(end), "{name}");
                assert!(text.len() > 4 * 4_000, "{name}: {} bytes", text.len());
            }
        }
    }
    f.finish().await;
}
