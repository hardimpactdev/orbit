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

// ---- realtime voice ---------------------------------------------------------------------------

use conn_provider::voice::{
    MAX_SEED_ITEMS, MAX_SEED_TOKENS, Sdp, SeedItem, Speaker, StartVoiceInput, VoiceCall, VoiceEnd,
    VoiceEvent, VoiceRefusal, estimated_tokens,
};

const OFFER: &str = "v=0\r\na=ice-pwd:synthetic-offer-secret\r\n";
const ANSWER: &str = "v=0\r\na=ice-pwd:synthetic-answer-secret\r\n";

/// A scripted realtime API. A test decides with files beside the fake what it sends: `before`
/// and `after` the start's reply, `refuse` instead of it, `stopped` after a stop, and `emit` on
/// `test/emit`.
const REALTIME: &str = r#"    *'"method":"thread/settings/update"'*) emit "{\"id\":$id,\"result\":{}}" ;;
    *'"method":"thread/resume"'*) emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th1\"}}}" ;;
    *'"method":"thread/realtime/start"'*)
      if test -e "$0.refuse"; then emit "{\"id\":$id,\"error\":$(cat "$0.refuse")}"; continue; fi
      cat "$0.before" 2>/dev/null
      emit "{\"id\":$id,\"result\":{}}"
      cat "$0.after" 2>/dev/null ;;
    *'"method":"thread/realtime/stop"'*)
      emit "{\"id\":$id,\"result\":{}}"
      cat "$0.stopped" 2>/dev/null ;;
    *'"method":"test/emit"'*) cat "$0.emit"; emit "{\"id\":$id,\"result\":{}}" ;;
    *'"method":"thread/unsubscribe"'*)
      emit "{\"id\":$id,\"result\":{\"status\":\"unsubscribed\"}}"
      cat "$0.unloads" 2>/dev/null
      emit '{"method":"thread/closed","params":{"threadId":"th1"}}' ;;
    *'"method":"test/exit"'*) exit 3 ;;"#;

fn realtime(method: &str, thread: &str, mut fields: Value) -> Value {
    fields["threadId"] = json!(thread);
    json!({"method": format!("thread/realtime/{method}"), "params": fields})
}

fn sdp(thread: &str) -> Value {
    realtime("sdp", thread, json!({"sdp": ANSWER}))
}

fn started(session: &str) -> Value {
    realtime(
        "started",
        "th1",
        json!({"realtimeSessionId": session, "version": "v3"}),
    )
}

fn closed() -> Value {
    realtime("closed", "th1", json!({"reason": "requested"}))
}

fn segment(session: &str, id: &str, role: &str, text: &str) -> Value {
    realtime(
        "item/completed",
        "th1",
        json!({"item": {"type": "transcriptSegment", "id": id, "realtimeSessionId": session,
            "observedAtMs": 1_800_000_000_000_u64, "role": role, "text": text}}),
    )
}

impl Fixture {
    async fn realtime(name: &str) -> Self {
        let f = Self::open(
            name,
            &script_with("null", &[], REALTIME),
            Duration::from_secs(1),
        )
        .await;
        f.sends("after", &[started("rt1"), sdp("th1")]);
        f.sends("stopped", &[closed()]);
        f
    }

    fn sends(&self, moment: &str, frames: &[Value]) {
        let text: String = frames.iter().map(|f| format!("{f}\n")).collect();
        std::fs::write(self.dir.join(format!("codex.{moment}")), text).unwrap();
    }

    async fn emit(&self, frames: &[Value]) {
        self.sends("emit", frames);
        self.provider
            .server
            .request("test/emit", json!({}))
            .await
            .unwrap();
    }

    fn voice(&self, seed: Vec<SeedItem>) -> StartVoiceInput {
        StartVoiceInput {
            thread_id: "t1".into(),
            provider_thread: self.thread.clone(),
            offer: Sdp::new(OFFER.into()).unwrap(),
            seed,
            model_selection: selection(),
            runtime_policy: policy(),
            deadline: tokio::time::Instant::now() + Duration::from_secs(3),
        }
    }

    async fn call(&self) -> VoiceCall {
        self.session
            .start_voice_call(self.voice(vec![]))
            .await
            .unwrap()
    }

    /// A call that got its answer.
    async fn answered(&self) -> VoiceCall {
        let mut call = self.call().await;
        assert_eq!(next(&mut call).await, answer());
        call
    }

    fn count(&self, method: &str) -> usize {
        all_frames(self)
            .iter()
            .filter(|v| v["method"] == method)
            .count()
    }
}

fn answer() -> VoiceEvent {
    VoiceEvent::Answer(Sdp::new(ANSWER.into()).unwrap())
}

async fn next(call: &mut VoiceCall) -> VoiceEvent {
    tokio::time::timeout(Duration::from_secs(10), call.events.recv())
        .await
        .expect("a call event within 10 s")
        .expect("the call reports its end")
}

async fn until_count(f: &Fixture, method: &str, count: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.count(method) < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{count} {method} within 10 s"));
}

/// One call has the native thread from its request to its teardown, however it ends, and what
/// is late or repeated never reaches the next call.
#[tokio::test]
async fn realtime_owner_lifetime() {
    let mut f = Fixture::realtime("realtime-lifetime").await;

    // The answer may come before the start's reply.
    f.sends("before", &[sdp("th1"), started("rt1")]);
    f.sends("after", &[]);
    let mut call = f.answered().await;
    let frames = all_frames(&f);
    let at = |method: &str| frames.iter().position(|v| v["method"] == method).unwrap();
    assert_eq!(
        frames[at("thread/realtime/start")]["params"],
        json!({"threadId": "th1", "version": "v3", "outputModality": "audio",
            "transport": {"type": "webrtc", "sdp": OFFER}})
    );
    // Turns Codex starts by itself take the thread's permissions, so those are set first.
    let settings = &frames[at("thread/settings/update")]["params"];
    assert!(at("thread/settings/update") < at("thread/realtime/start"));
    assert_eq!(settings["threadId"], "th1");
    assert_eq!(settings["approvalPolicy"], "untrusted");
    assert_eq!(settings["sandboxPolicy"]["type"], "readOnly");
    assert!(settings.get("input").is_none());
    assert!(!format!("{call:?} {:?} {:?}", f.voice(vec![]), answer()).contains("synthetic"));

    // Nothing else gets the thread meanwhile, and nothing reaches Codex for it.
    assert_eq!(
        f.session
            .start_voice_call(f.voice(vec![]))
            .await
            .unwrap_err(),
        VoiceRefusal::Busy
    );
    assert!(
        f.session
            .start_turn(turn(&f.thread, 1, "hi"))
            .await
            .is_err()
    );
    assert_eq!(f.count("turn/start"), 0);
    // Another thread's end, and a repeated answer.
    f.emit(&[realtime("closed", "th2", json!({})), sdp("th1")])
        .await;
    assert!(call.events.try_recv().is_err());

    // Hang-up, twice.
    call.hang_up.notify_one();
    assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::HungUp));
    call.hang_up.notify_one();
    assert!(call.events.recv().await.is_none());
    assert_eq!(f.count("thread/realtime/stop"), 1);

    // The caller goes away before anything was sent: Codex never hears of the call.
    f.sends("before", &[]);
    drop(f.call().await);
    // And during set-up, with the start sent but no answer yet: the call is stopped.
    let call = retry(&f).await;
    until_count(&f, "thread/realtime/start", 2).await;
    drop(call);
    until_count(&f, "thread/realtime/stop", 2).await;
    f.sends("after", &[started("rt2"), sdp("th1")]);

    // Codex reports an error. Its text can quote the signaling, so only the reason leaves.
    let mut call = retry(&f).await;
    assert_eq!(next(&mut call).await, answer());
    let stops = f.count("thread/realtime/stop");
    f.emit(&[realtime(
        "error",
        "th1",
        json!({"message": format!("bad {OFFER}")}),
    )])
    .await;
    assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::Failed));
    assert_eq!(f.count("thread/realtime/stop"), stops + 1);

    // Codex closes the call: there is nothing to stop.
    let mut call = f.answered().await;
    f.emit(&[closed()]).await;
    assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::Closed));
    assert_eq!(f.count("thread/realtime/stop"), stops + 1);

    // A stop Codex never confirms frees the thread too. The late end of that call, and what
    // else it still says, leaves the next call alone: Codex says it before the thread's old life
    // ends (`thread/closed`), and the call waits for that.
    f.sends("stopped", &[]);
    let mut call = f.answered().await;
    call.hang_up.notify_one();
    assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::HungUp));
    f.sends(
        "unloads",
        &[
            realtime("error", "th1", json!({"message": "late"})),
            closed(),
        ],
    );
    f.sends("stopped", &[closed()]);
    let mut call = f.answered().await;
    assert_eq!(f.count("thread/unsubscribe"), 1);
    call.hang_up.notify_one();
    assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::HungUp));
    // A confirmed end needs no such parting.
    let mut call = f.answered().await;
    assert_eq!(f.count("thread/unsubscribe"), 1);
    call.hang_up.notify_one();
    assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::HungUp));

    // Without an answer the call times out and is stopped.
    f.sends("before", &[]);
    f.sends("after", &[started("rt3")]);
    let stops = f.count("thread/realtime/stop");
    let mut call = f.call().await;
    assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::TimedOut));
    assert_eq!(f.count("thread/realtime/stop"), stops + 1);

    // A Codex without the API refuses: visible, and nothing to stop.
    for (refusal, end) in [
        (
            json!({"code": -32601, "message": "synthetic"}),
            VoiceEnd::Unsupported,
        ),
        (
            json!({"code": -32600, "message": "Invalid request: unknown variant"}),
            VoiceEnd::Unsupported,
        ),
        (json!({"code": -32603, "message": OFFER}), VoiceEnd::Failed),
    ] {
        f.sends("refuse", &[refusal]);
        let mut call = f.call().await;
        assert_eq!(next(&mut call).await, VoiceEvent::Ended(end));
    }
    std::fs::remove_file(f.dir.join("codex.refuse")).unwrap();
    assert_eq!(f.count("thread/realtime/stop"), stops + 1);
    f.sends("after", &[started("rt4"), sdp("th1")]);

    // The app-server dies. The next call loads the same native thread on a new one.
    let mut call = f.answered().await;
    let resumes = f.count("thread/resume");
    let server = f.provider.server.clone();
    let _ = server.request("test/exit", json!({})).await;
    assert_eq!(
        next(&mut call).await,
        VoiceEvent::Ended(VoiceEnd::ProviderLost)
    );
    let call = f.answered().await;
    assert_eq!(f.count("thread/resume"), resumes + 1);
    drop(call);

    // After the call a text turn runs, once, on the same thread.
    tokio::time::timeout(Duration::from_secs(5), async {
        while f
            .session
            .start_turn(turn(&f.thread, 1, "hi"))
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the retried send starts");
    f.until_terminal().await;
    assert_eq!(f.count("turn/start"), 1);

    // A closing session stops its call before it leaves a shared app-server.
    let other = f.second_session().await;
    let stops = f.count("thread/realtime/stop");
    let mut call = f.answered().await;
    f.session.close().await;
    assert_eq!(
        next(&mut call).await,
        VoiceEvent::Ended(VoiceEnd::ProviderLost)
    );
    assert_eq!(f.count("thread/realtime/stop"), stops + 1);
    assert_eq!(
        f.session
            .start_voice_call(f.voice(vec![]))
            .await
            .unwrap_err(),
        VoiceRefusal::Unavailable
    );
    other.close().await;
    f.finish().await;
}

/// A call, once the one before freed the thread.
async fn retry(f: &Fixture) -> VoiceCall {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match f.session.start_voice_call(f.voice(vec![])).await {
                Ok(call) => return call,
                Err(refusal) => assert_eq!(refusal, VoiceRefusal::Busy),
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the ended call freed the thread")
}

/// A running text turn keeps the thread: a call is refused before Codex hears of it.
#[tokio::test]
async fn realtime_owner_lifetime_leaves_a_running_turn_alone() {
    let cases = format!(
        "{REALTIME}\n{}",
        r#"    *'"method":"turn/start"'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"busy\",\"startedAt\":null}}}" ;;"#
    );
    let mut f = Fixture::open(
        "realtime-busy",
        &script_with("null", &[], &cases),
        Duration::from_secs(1),
    )
    .await;
    f.session
        .start_turn(turn(&f.thread, 1, "work"))
        .await
        .unwrap();
    assert_eq!(
        f.session
            .start_voice_call(f.voice(vec![]))
            .await
            .unwrap_err(),
        VoiceRefusal::Busy
    );
    f.emit(&[serde_json::from_str(&turn_frame("turn/completed", "busy", "completed")).unwrap()])
        .await;
    assert_eq!(terminals(&f.until_terminal().await).len(), 1);
    assert_eq!(f.count("thread/realtime/start"), 0);
    f.finish().await;
}

/// `initialItems` are the seed in order, within both of Codex's limits whatever they hold.
#[tokio::test]
async fn realtime_initial_items() {
    let f = Fixture::realtime("realtime-seed").await;
    let item = |role, text: String| SeedItem { role, text };
    let mut sent = Vec::new();
    for seed in [
        vec![
            item(Speaker::User, "synthetic question".into()),
            item(Speaker::Assistant, "synthetic answer".into()),
        ],
        vec![],
        (0..200)
            .map(|n| item(Speaker::User, format!("message {n}")))
            .collect(),
        (0..9)
            .map(|n| {
                item(
                    Speaker::Assistant,
                    format!("{n}{}", "\u{1f600}".repeat(1100)),
                )
            })
            .collect(),
    ] {
        let mut call = f.session.start_voice_call(f.voice(seed)).await.unwrap();
        assert_eq!(next(&mut call).await, answer());
        call.hang_up.notify_one();
        assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::HungUp));
        let start = all_frames(&f)
            .into_iter()
            .rfind(|v| v["method"] == "thread/realtime/start")
            .unwrap();
        sent.push(start["params"]["initialItems"].clone());
    }
    assert_eq!(
        sent[0],
        json!([{"role": "user", "text": "synthetic question"},
            {"role": "assistant", "text": "synthetic answer"}])
    );
    assert!(sent[1].is_null(), "an empty history sends no items");
    assert_eq!(sent[2].as_array().unwrap().len(), MAX_SEED_ITEMS);
    assert_eq!(sent[2][127]["text"], "message 199");
    let tokens: usize = sent[3]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| estimated_tokens(i["text"].as_str().unwrap()))
        .sum();
    assert!(tokens <= MAX_SEED_TOKENS && tokens > MAX_SEED_TOKENS / 2);
    assert!(
        sent[3].as_array().unwrap().last().unwrap()["text"]
            .as_str()
            .unwrap()
            .starts_with('8')
    );
    f.finish().await;
}

/// Speech that starts no turn: shown once, also when its last words come after the call closed,
/// with no model call at the hang-up. The next text goes to the same native thread, which
/// holds the exchange Codex saved.
#[tokio::test]
async fn realtime_direct_tail_once() {
    let mut f = Fixture::realtime("realtime-tail").await;
    let mut call = f.answered().await;
    let first = segment("rt1", "i1", "user", "same words");
    f.emit(&[
        first.clone(),
        first,
        realtime(
            "transcript/done",
            "th1",
            json!({"role": "user", "text": "same words"}),
        ),
        segment("rt1", "i2", "assistant", "a synthetic reply"),
        segment("rt1", "i3", "user", "same words"),
    ])
    .await;
    // Codex commits the last words, and saves the exchange, around the close.
    f.sends(
        "stopped",
        &[
            segment("rt1", "i4", "assistant", "before the close"),
            closed(),
            segment("rt1", "i5", "assistant", "after the close"),
            realtime(
                "item/completed",
                "th1",
                json!({"item": {"type": "sessionInputSaved", "id": "s1",
                    "realtimeSessionId": "rt1", "input": "<realtime_wrapper>synthetic",
                    "input_item_id": "in1", "reason": "sessionEnd",
                    "source_event_ids": ["i1", "i2", "i3", "i4", "i5"]}}),
            ),
        ],
    );
    call.hang_up.notify_one();
    assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::HungUp));
    assert_eq!(f.count("turn/start"), 0, "a hang-up calls no model");
    f.session
        .start_turn(turn(&f.thread, 1, "and in text?"))
        .await
        .unwrap();
    let events = f.until_terminal().await;
    let said: Vec<(Value, Value, Value)> = events
        .iter()
        .filter(|e| e["type"] == "message.updated")
        .map(|e| {
            let m = &e["message"];
            (m["role"].clone(), m["text"].clone(), m["threadId"].clone())
        })
        .collect();
    let expected: Vec<(Value, Value, Value)> = [
        ("user", "same words"),
        ("assistant", "a synthetic reply"),
        ("user", "same words"),
        ("assistant", "before the close"),
        ("assistant", "after the close"),
    ]
    .map(|(role, text)| (json!(role), json!(text), json!("t1")))
    .to_vec();
    assert_eq!(said, expected);
    assert!(
        !events
            .iter()
            .any(|e| e.to_string().contains("realtime_wrapper"))
    );
    assert!(!events.iter().any(|e| e["type"] == "continuation.requested"));
    let frames = all_frames(&f);
    let turns: Vec<_> = frames
        .iter()
        .filter(|v| v["method"] == "turn/start")
        .collect();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["params"]["threadId"], "th1");
    assert_eq!(turns[0]["params"]["input"][0]["text"], "and in text?");
    assert!(!frames.iter().any(|v| v["method"] == "thread/inject_items"));
    f.finish().await;
}

/// The whole handoff on the wire: Codex starts the turn, the run shows it, and Conn sends no
/// `turn/start` for it. Text goes on afterwards on the same native thread.
#[tokio::test]
async fn realtime_handoff_once_on_the_wire() {
    let mut f = Fixture::realtime("realtime-handoff").await;
    let mut call = f.answered().await;
    let turn_row = |id: &str, status: &str| json!({"id": id, "status": status, "startedAt": 1, "completedAt": 3});
    f.emit(&[
        json!({"method": "turn/started", "params": {"threadId": "th1", "turn": turn_row("v1", "inProgress")}}),
        json!({"method": "item/completed", "params": {"threadId": "th1", "turnId": "v1",
            "item": {"type": "mcpToolCall", "id": "tool1", "server": "orbit", "tool": "project-show",
                "arguments": {"project": "synthetic"}, "status": "completed",
                "result": {"content": [{"type": "text", "text": "synthetic project"}]}}}}),
        json!({"method": "turn/completed", "params": {"threadId": "th1", "turn": turn_row("v1", "completed")}}),
    ])
    .await;
    let asked = tokio::time::timeout(
        Duration::from_secs(5),
        crate::session::tests::until(&mut f.events, "continuation.requested"),
    )
    .await
    .expect("the voice turn asks for its run");
    assert_eq!(asked.last().unwrap()["delivery"], "voice");
    call.hang_up.notify_one();
    assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::HungUp));
    let mut input = turn(&f.thread, 1, "Voice request");
    input.message.created_by = conn_contract::OrchestrationV2Actor::Agent;
    input.message.creation_source = conn_contract::OrchestrationV2CreationSource::Provider;
    f.session.start_turn(input.clone()).await.unwrap();
    let events = f.until_terminal().await;
    assert_eq!(
        terminals(&events),
        [(ids::provider_turn_id(DRIVER, "v1"), "completed".to_owned())]
    );
    let tools = events
        .iter()
        .filter(|e| e["turnItem"]["type"] == "dynamic_tool")
        .count();
    assert_eq!(tools, 1);
    assert_eq!(f.count("turn/start"), 0);
    // Its run again finds no turn, and still prompts nothing.
    assert!(f.session.start_turn(input).await.is_err());
    assert_eq!(f.count("turn/start"), 0);
    f.session
        .start_turn(turn(&f.thread, 2, "text"))
        .await
        .unwrap();
    f.until_terminal().await;
    let start = all_frames(&f)
        .into_iter()
        .find(|v| v["method"] == "turn/start")
        .unwrap();
    assert_eq!(start["params"]["threadId"], "th1");
    f.finish().await;
}

/// After a stop Codex never confirmed, the next call's answer counts whatever its order, and
/// nothing the old call still says does.
#[tokio::test]
async fn realtime_owner_lifetime_after_an_unconfirmed_stop() {
    let f = Fixture::realtime("realtime-unconfirmed").await;
    let new = "v=0\r\ns=the new answer\r\n";
    let answers = |sdp: &str| realtime("sdp", "th1", json!({"sdp": sdp}));
    let new_answer = VoiceEvent::Answer(Sdp::new(new.into()).unwrap());
    for late in [
        vec![],
        vec![
            answers("v=0\r\ns=a late old answer\r\n"),
            realtime("error", "th1", json!({"message": "late"})),
            closed(),
        ],
    ] {
        // One call without an answer and one with, both without a `closed`.
        for first in [vec![], vec![started("rt1"), sdp("th1")]] {
            f.sends("before", &[]);
            f.sends("after", &first);
            f.sends("stopped", &[]);
            let mut call = f.call().await;
            if first.is_empty() {
                let starts = f.count("thread/realtime/start");
                until_count(&f, "thread/realtime/start", starts.max(1)).await;
            } else {
                assert_eq!(next(&mut call).await, answer());
            }
            call.hang_up.notify_one();
            assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::HungUp));

            f.sends("unloads", &late);
            f.sends("before", &[answers(new), started("rt2")]);
            f.sends("after", &[]);
            f.sends("stopped", &[closed()]);
            let before = all_frames(&f).len();
            let mut call = f.call().await;
            assert_eq!(next(&mut call).await, new_answer);
            // The thread's old life ended before the new call began.
            let methods: Vec<Value> = all_frames(&f)
                .split_off(before)
                .into_iter()
                .map(|frame| frame["method"].clone())
                .filter(|m| m != "config/read" && m != "thread/settings/update")
                .collect();
            assert_eq!(
                methods,
                [
                    "thread/unsubscribe",
                    "thread/resume",
                    "thread/realtime/start"
                ]
            );
            assert!(call.events.try_recv().is_err());
            call.hang_up.notify_one();
            assert_eq!(next(&mut call).await, VoiceEvent::Ended(VoiceEnd::HungUp));
        }
    }
    f.finish().await;
}

/// Codex refuses the stop of a voice turn: the error that callers log does not quote it.
#[tokio::test]
async fn realtime_handoff_once_refused_stop_keeps_codexs_words_out() {
    let cases = format!(
        "{}\n{REALTIME}",
        r#"    *'"method":"turn/interrupt"'*|*'"method":"turn/steer"'*)
      emit "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"no: a=ice-pwd:synthetic-quoted\"}}" ;;"#
    );
    let f = Fixture::open(
        "realtime-refused-stop",
        &script_with("null", &[], &cases),
        Duration::from_secs(1),
    )
    .await;
    f.sends("after", &[started("rt1"), sdp("th1")]);
    f.sends("stopped", &[closed()]);
    let _call = f.answered().await;
    f.emit(&[
        json!({"method": "turn/started", "params": {"threadId": "th1",
        "turn": {"id": "v1", "status": "inProgress", "startedAt": 1}}}),
    ])
    .await;
    let mut input = turn(&f.thread, 1, "Voice request");
    input.message.created_by = conn_contract::OrchestrationV2Actor::Agent;
    input.message.creation_source = conn_contract::OrchestrationV2CreationSource::Provider;
    let steer = conn_provider::SteerInput {
        thread_id: input.thread_id.clone(),
        run_id: input.run_id.clone(),
        provider_thread: f.thread.clone(),
        provider_turn_id: from_json(json!(ids::provider_turn_id(DRIVER, "v1"))).unwrap(),
        message: conn_provider::TurnMessage::user("m2".into(), "more".into(), vec![]),
        model_selection: None,
        app_context: vec![],
    };
    f.session.start_turn(input).await.unwrap();
    let stop = InterruptInput {
        provider_thread: f.thread.clone(),
        provider_turn_id: steer.provider_turn_id.clone(),
    };
    let steered = f.session.steer_turn(steer).await.unwrap_err().to_string();
    let stopped = f
        .session
        .interrupt_turn(stop)
        .await
        .unwrap_err()
        .to_string();
    for error in [steered, stopped] {
        assert!(error.contains("Codex did not take"), "{error}");
        assert!(!error.contains("ice-pwd"), "{error}");
    }
    f.finish().await;
}
