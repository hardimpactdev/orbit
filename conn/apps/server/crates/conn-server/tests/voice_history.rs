//! What is said in a voice call, through the engine, its store and the real Codex provider,
//! with a scripted `codex app-server`: a call's last words outlive a restart, no typed turn or
//! next call overtakes a slow end, and no credential is stored.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use conn_engine::{Engine, EngineConfig, ProjectConfig, SqliteEngine, StartVoiceCall};
use conn_engine::{Subscription, VoiceCallEvent, VoiceCallRefusal};
use conn_provider::realtime::{CallEnd, Sdp};
use serde_json::{Value, json};

/// The offer's `s=` line picks what is said. Every stop saves the tail, which the input log
/// notes as `SAVED`, and gives one `closed`. For `s=slow` that comes once `<script>.go` exists.
/// A message `hang` starts a turn that never ends.
const APP_SERVER: &str = r#"#!/bin/sh
emit() { printf '%s\n' "$1"; }
field() { printf '%s' "$line" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
heard() { emit "{\"method\":\"thread/realtime/item/completed\",\"params\":{\"threadId\":\"$th\",\"item\":{\"realtimeSessionId\":\"rt$calls\",\"id\":\"$1\",\"type\":\"transcriptSegment\",\"role\":\"$2\",\"text\":\"$3\"}}}"; }
finish() {
  heard last assistant "last words $calls"
  printf '%s\n' '{"method":"SAVED"}' >> "$0.stdin"
  emit "{\"method\":\"thread/realtime/closed\",\"params\":{\"threadId\":\"$th\",\"reason\":\"requested\"}}"
}
n=0
calls=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$0.stdin"
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) emit "{\"id\":$id,\"result\":{\"userAgent\":\"Conn/0.180.0 (x)\"}}" ;;
    *'"method":"config/read"'*) emit "{\"id\":$id,\"result\":{\"config\":{}}}" ;;
    *'"method":"thread/start"'*)
      n=$((n+1))
      emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th$n\",\"createdAt\":1,\"updatedAt\":2}}}" ;;
    *'"method":"thread/resume"'*)
      emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"$(field threadId)\"}}}" ;;
    *'"method":"turn/start"'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"tu$id\",\"startedAt\":null}}}"
      case "$line" in *'"text":"hang"'*) continue ;; esac
      emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"$(field threadId)\",\"turn\":{\"id\":\"tu$id\",\"status\":\"completed\",\"completedAt\":3}}}" ;;
    *'"method":"thread/realtime/start"'*)
      th=$(field threadId)
      calls=$((calls+1))
      slow=0
      case "$line" in *'s=slow'*) slow=1 ;; esac
      emit "{\"id\":$id,\"result\":{}}"
      emit "{\"method\":\"thread/realtime/sdp\",\"params\":{\"threadId\":\"$th\",\"sdp\":\"v=0\\r\\ns=answer\\r\\n\"}}"
      case "$line" in *'s=secret'*)
        heard s1 user 'the basic idea is to use api_key=synthetic-key-1 for it'
        heard s2 assistant 'I will send Authorization: Bearer synthetic-key-2 then'
        heard s3 user 'set the header to Basic ZGVtbzpwdw== for basic auth'
        heard s4 assistant 'your password is synthetic1 then'
        heard s5 user 'tokenType: Bearer\naccessToken: synthetic-secret\nregion: west'
        heard s6 assistant 'tokenType: Bearer\r\n  accessToken: syntheticopaquevalue\r\nregion: west'
        heard s7 user 'accessToken:\n  \"eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHg=\"\nok'
        heard s8 user 'type: Bearer\r\n  \"eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHg=\"\r\nok'
        heard s9 assistant '**Token**: synthetic-secret (staging)' ;;
      esac
      case "$line" in *'s=matrix'*) cat "$0.speech" ;; esac ;;
    *'"method":"thread/realtime/stop"'*)
      emit "{\"id\":$id,\"result\":{}}"
      if [ "$slow" = 1 ]; then
        ( while [ ! -e "$0.go" ]; do sleep 0.02; done; rm "$0.go"; finish ) &
      else finish; fi ;;
    '{"id":'*'"method":'*) emit "{\"id\":$id,\"result\":{}}" ;;
  esac
done
"#;

type Call = Subscription<VoiceCallEvent, VoiceCallRefusal>;

struct World {
    dir: PathBuf,
    engine: Arc<SqliteEngine>,
}

impl World {
    /// An engine on a new folder, with one idle Codex thread for each of `threads`.
    async fn open(name: &str, threads: &[&str]) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "conn-voice-{name}-{}",
            conn_support::hex::random_hex(6)
        ));
        std::fs::create_dir_all(dir.join("project")).expect("project folder");
        conn_support::test_util::executable(&dir.join("codex"), APP_SERVER).expect("script");
        let world = Self {
            engine: engine(&dir),
            dir,
        };
        let project = world.dir.join("project").to_string_lossy().into_owned();
        for thread in threads {
            world
                .send(json!({
                    "type": "thread.create", "commandId": format!("create-{thread}"),
                    "threadId": thread, "projectId": SqliteEngine::project_id_for(&project),
                    "title": "T", "modelSelection": {"instanceId": "codex", "model": "gpt-6-luna"},
                    "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
                    "worktreePath": null, "createdBy": "user", "creationSource": "web",
                }))
                .await;
            world.say(thread, "hello", "user").await;
            world.run_is(thread, 0, "completed").await;
        }
        world
    }

    async fn send(&self, command: Value) {
        let command = conn_contract::from_json(command).expect("a command");
        self.engine.dispatch(command).await.expect("accepted");
    }

    async fn say(&self, thread: &str, text: &str, by: &str) {
        let id = format!("{thread}-{text}").replace(' ', "-");
        self.send(json!({
            "type": "message.dispatch", "commandId": id, "threadId": thread,
            "messageId": format!("m-{id}"), "text": text, "attachments": [],
            "dispatchMode": {"type": "start_immediately"}, "createdBy": by,
            "creationSource": if by == "user" { "web" } else { "mcp" },
        }))
        .await;
    }

    async fn view(&self, thread: &str) -> Value {
        let view = self.engine.get_thread_projection(thread.into()).await;
        conn_contract::to_json(&view.expect("projection"))
    }

    async fn run_is(&self, thread: &str, run: usize, status: &str) {
        for _ in 0..500 {
            if self.view(thread).await["runs"][run]["status"] == status {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "{thread} run {run}: {}",
            self.view(thread).await["runs"][run]
        );
    }

    fn call(&self, thread: &str, id: &str, kind: &str) -> Call {
        self.engine.start_voice_call(StartVoiceCall {
            owner: 1,
            call_id: id.into(),
            thread_id: thread.into(),
            offer: Sdp::new(format!("v=0\r\ns={kind}\r\na=ice-pwd:synthetic-pwd\r\n")),
        })
    }

    async fn hang_up(&self, thread: &str, id: &str, call: &mut Call) {
        self.engine.stop_voice_call(1, thread, id).expect("a stop");
        assert_eq!(
            heard(call).await,
            Ok(VoiceCallEvent::Ended(CallEnd::Stopped)),
            "the call ends as stopped"
        );
    }

    /// What Codex got and saved, as short names in order.
    fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("codex.stdin"))
            .expect("the input log")
            .lines()
            .map(|line| serde_json::from_str(line).expect("a frame"))
            .collect()
    }

    fn at(&self, method: &str) -> Vec<usize> {
        let log = self.log();
        (0..log.len())
            .filter(|at| log[*at]["method"] == method)
            .collect()
    }

    fn go(&self) {
        std::fs::write(self.dir.join("codex.go"), "").expect("let Codex catch up");
    }

    async fn close(self) {
        self.engine.shutdown().await;
        drop(self.engine);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn engine(dir: &std::path::Path) -> Arc<SqliteEngine> {
    let codex = conn_provider_codex::CodexProvider::new(
        "codex".into(),
        conn_provider_codex::CodexConfig {
            binary: dir.join("codex"),
            home_path: Some(dir.to_owned()),
            status_probe: false,
            model_manifest: conn_provider::testing::hub_catalog("codex", "gpt-6-luna"),
            call_stop_timeout: Duration::from_millis(300),
            ..Default::default()
        },
    );
    let mut config = EngineConfig::new(dir.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "P".into(),
        workspace_root: dir.join("project").to_string_lossy().into_owned(),
    }];
    config.providers = vec![Arc::new(codex)];
    Arc::new(SqliteEngine::open(config).expect("open engine"))
}

async fn heard(call: &mut Call) -> Result<VoiceCallEvent, VoiceCallRefusal> {
    tokio::time::timeout(Duration::from_secs(10), call.recv())
        .await
        .expect("the call says something")
        .expect("the call's stream is open")
}

async fn answered(call: &mut Call) {
    let answer = heard(call).await;
    assert!(
        matches!(answer, Ok(VoiceCallEvent::Answer(_))),
        "{answer:?}"
    );
}

/// What the thread shows as `text`: its messages, and its visible turn items.
fn shown(view: &Value, text: &str) -> (usize, usize) {
    let count = |rows: &Value, item: &str| {
        let rows = rows.as_array().expect("rows");
        let row = |row: &&Value| {
            if item.is_empty() {
                row["text"] == text
            } else {
                row[item]["text"] == text
            }
        };
        rows.iter().filter(row).count()
    };
    (
        count(&view["messages"], ""),
        count(&view["visibleTurnItems"], "item"),
    )
}

/// A restart in the middle of a call: the words that its stop completes are in the thread
/// afterwards, once. A turn that was running is left for the restart, which continues it.
#[tokio::test]
async fn last_words_survive_a_restart() {
    let mut world = World::open("restart", &["t1", "t2"]).await;
    let mut call = world.call("t1", "c", "plain");
    answered(&mut call).await;
    world.say("t2", "hang", "user").await;
    world.run_is("t2", 1, "running").await;

    // As `serve` does: the mark first, then the connections, then the sessions.
    world.engine.begin_shutdown();
    drop(call);
    world.engine.shutdown().await;
    assert_eq!(world.view("t2").await["runs"][1]["status"], "running");
    drop(world.engine);

    world.engine = engine(&world.dir);
    let view = world.view("t1").await;
    assert_eq!(shown(&view, "last words 1"), (1, 1), "{}", view["messages"]);
    for _ in 0..500 {
        if world.view("t2").await["runs"][2]["restartContinuationOfRunId"].is_string() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let runs = world.view("t2").await["runs"].clone();
    assert_eq!(runs[2]["restartContinuationOfRunId"], runs[1]["id"]);
    world.close().await;
}

/// Codex takes longer to end a call than its owner waits. The owner is free, but a queued and
/// an immediate typed turn, and what the next call starts from, wait for that end.
#[tokio::test]
async fn nothing_overtakes_a_slow_end() {
    let world = World::open("slow", &["t1"]).await;
    for (round, queued) in [(1, true), (2, false)] {
        let id = format!("c{round}");
        let mut call = world.call("t1", &id, "slow");
        answered(&mut call).await;
        let text = format!("typed {round}");
        if queued {
            world.say("t1", &text, "agent").await;
        }
        world.hang_up("t1", &id, &mut call).await;
        if !queued {
            world.say("t1", &text, "user").await;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(world.at("SAVED").len(), round - 1);
        assert_eq!(
            world.at("turn/start").len(),
            round,
            "round {round}: the turn starts before Codex saved the call"
        );
        world.go();
        world.run_is("t1", round, "completed").await;
        assert!(world.at("SAVED").last() < world.at("turn/start").last());
        assert_eq!(world.at("thread/realtime/stop").len(), round);
    }

    let mut call = world.call("t1", "c3", "slow");
    answered(&mut call).await;
    world.hang_up("t1", "c3", &mut call).await;
    let mut next = world.call("t1", "c4", "plain");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(world.at("thread/realtime/start").len(), 3);
    world.go();
    answered(&mut next).await;
    let log = world.log();
    let start = &log[*world.at("thread/realtime/start").last().expect("a start")];
    let seed = start["params"]["initialItems"].as_array().expect("a seed");
    assert_eq!(
        seed.last(),
        Some(&json!({"role": "assistant", "text": "last words 3"}))
    );
    // Codex kept the tail itself: nothing was sent again.
    assert!(world.at("thread/inject_items").is_empty());
    assert_eq!(world.at("turn/start").len(), 3);
    world.hang_up("t1", "c4", &mut next).await;
    world.close().await;
}

/// A credential that is said is not stored. The words around it are, as the same messages.
#[tokio::test]
async fn a_spoken_credential_is_not_stored() {
    let world = World::open("secret", &["t1"]).await;
    let mut call = world.call("t1", "c", "secret");
    answered(&mut call).await;
    world.hang_up("t1", "c", &mut call).await;
    let view = world.view("t1").await;
    let events = world.engine.stored_events(0, 10_000).await.expect("events");
    let stored = format!("{view}{}", serde_json::to_string(&events).expect("json"));
    for hidden in ["synthetic", "ZGVtbzpwdw", "eHh4", "ice-pwd"] {
        assert!(!stored.contains(hidden), "{hidden} is stored");
    }
    for said in [
        "the basic idea is to use api_key=[REDACTED] for it",
        "I will send Authorization: [REDACTED] [REDACTED] then",
        "set the header to Basic [REDACTED] for basic auth",
        "your password is [REDACTED] then",
        "tokenType: Bearer\naccessToken: [REDACTED]\nregion: west",
        "tokenType: Bearer\r\n  accessToken: [REDACTED]\r\nregion: west",
        "accessToken:\n  \"[REDACTED]\"\nok",
        "type: Bearer\r\n  \"[REDACTED]\"\r\nok",
        "**Token**: [REDACTED] (staging)",
    ] {
        assert_eq!(shown(&view, said), (1, 1), "{said}: {}", view["messages"]);
    }
    world.close().await;
}

/// Every form of the shared matrix of `redact::conversation`, as both stored rows.
#[tokio::test]
async fn no_spoken_form_of_a_credential_is_stored() {
    let matrix: Value = serde_json::from_str(include_str!(
        "../../conn-provider-support/testdata/conversation.json"
    ))
    .expect("the matrix");
    let cases = matrix["cases"].as_array().expect("cases");
    let world = World::open("matrix", &["t1"]).await;
    let frames: Vec<String> = cases
        .iter()
        .enumerate()
        .map(|(at, case)| {
            let role = ["user", "assistant"][at % 2];
            let item = json!({"type": "transcriptSegment", "realtimeSessionId": "rtm",
                "id": format!("m{at}"), "role": role, "text": case[0]});
            let params = json!({"threadId": "th1", "item": item});
            format!(
                "{}\n",
                json!({"method": "thread/realtime/item/completed", "params": params})
            )
        })
        .collect();
    std::fs::write(world.dir.join("codex.speech"), frames.concat()).expect("speech");
    let mut call = world.call("t1", "c", "matrix");
    answered(&mut call).await;
    world.hang_up("t1", "c", &mut call).await;
    let view = world.view("t1").await;
    for case in cases {
        let text = case[1].as_str().expect("a text");
        assert_eq!(shown(&view, text), (1, 1), "{text:?}");
    }
    let events = world.engine.stored_events(0, 10_000).await.expect("events");
    let stored = format!("{view}{}", serde_json::to_string(&events).expect("json"));
    for hidden in matrix["hidden"].as_array().expect("hidden") {
        let hidden = hidden.as_str().expect("a text");
        assert!(!stored.contains(hidden), "a credential is stored");
    }
    world.close().await;
}
