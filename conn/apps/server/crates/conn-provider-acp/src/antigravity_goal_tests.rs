use super::*;

/// A `/goal` turn of `agy` 1.6.4 up to the step its goal hook appended.
const BLOCKED: &str = include_str!("../testdata/antigravity/goal_block_transcript.jsonl");
const SECRET: &str = "synthetic-gemini-key-000";

struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("agy-goal-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn step(kind: &str, message: &str) -> String {
    let content =
        format!("It is provided by the system.\n\n<SYSTEM_MESSAGE>\n{message}\n</SYSTEM_MESSAGE>");
    format!("{}\n", json!({"type": kind, "content": content}))
}

fn input(transcript: &Path) -> Value {
    json!({"hookEventName": "PreInvocation", "conversationId": "c1", "invocationNum": 1,
        "initialNumSteps": 3, "transcriptPath": transcript})
}

fn answered(input: &Value, will_wake: bool) -> Value {
    answer(input.to_string().as_bytes(), |conversation| {
        assert_eq!(conversation, "c1");
        will_wake
    })
}

#[test]
fn the_hook_ends_only_a_blocked_goal_that_delegated_work_will_wake() {
    let folder = Folder::new();
    let blocked = folder.write("blocked.jsonl", BLOCKED);
    assert_eq!(
        answered(&input(&blocked), true),
        json!({"terminationBehavior": "terminate"})
    );
    assert_eq!(
        answered(&input(&blocked), false),
        json!({}),
        "nothing wakes it"
    );

    let goal = "Stop hook blocked termination: You are still working toward the user's goal.";
    for (name, text) in [
        (
            "a workspace Stop hook",
            step(
                "SYSTEM_MESSAGE",
                "Stop hook blocked termination: run the tests",
            ),
        ),
        (
            "a Stop hook that quotes the goal's",
            step(
                "SYSTEM_MESSAGE",
                &format!("Stop hook blocked termination: not \"{goal}\""),
            ),
        ),
        ("the model quotes it", step("PLANNER_RESPONSE", goal)),
        ("the user quotes it", step("USER_INPUT", goal)),
        (
            "a later step",
            format!("{BLOCKED}{}", step("USER_INPUT", "The child finished.")),
        ),
        (
            "a half-written line",
            format!("{BLOCKED}{{\"type\":\"SYSTEM_MES"),
        ),
        ("an empty transcript", String::new()),
    ] {
        let path = folder.write("other.jsonl", &text);
        assert_eq!(answered(&input(&path), true), json!({}), "{name}");
    }
}

#[test]
fn the_hook_fails_open_on_input_it_cannot_use() {
    let folder = Folder::new();
    let blocked = folder.write("blocked.jsonl", BLOCKED);
    let with = |name: &str, value: Value| {
        let mut input = input(&blocked);
        input[name] = value;
        input
    };
    for input in [
        with("conversationId", Value::Null),
        with("conversationId", json!("")),
        with("transcriptPath", Value::Null),
        with("transcriptPath", json!("")),
        with("transcriptPath", json!(folder.0.join("missing.jsonl"))),
        with("transcriptPath", json!(folder.0)),
        with("hookEventName", json!("PostInvocation")),
        json!([]),
    ] {
        assert_eq!(answered(&input, true), json!({}), "{input}");
    }
    assert_eq!(answer(b"not JSON", |_| true), json!({}));
}

#[test]
fn a_block_after_a_long_step_is_still_the_last_step() {
    let folder = Folder::new();
    let long = step("PLANNER_RESPONSE", &"x".repeat(200 * 1024));
    let path = folder.write("long.jsonl", &format!("{long}{BLOCKED}"));
    assert!(is_goal_block(&last_transcript_step(&path).unwrap()));
}

fn gate(will_wake: impl Fn(String) -> BoxFuture<'static, bool> + Send + Sync + 'static) -> Gate {
    let gate = Gate::default();
    assert!(gate.set(Arc::new(will_wake)).is_ok());
    gate
}

async fn asked(socket: &Path, conversation: &'static str) -> bool {
    let socket = socket.to_owned();
    tokio::task::spawn_blocking(move || ask(&socket, conversation))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_session_answers_its_own_conversation_and_silence_is_a_no() {
    use std::os::unix::fs::PermissionsExt;
    let folder = Folder::new();
    // As long as a real profile path: the socket then has a folder of its own.
    let deep = folder.0.join("d".repeat(MAX_SOCKET_PATH));
    std::fs::create_dir_all(&deep).unwrap();
    for run_temp in [&folder.0, &deep] {
        let listener = Listener::start(
            run_temp,
            gate(|conversation| Box::pin(async move { conversation == "own" })),
        )
        .unwrap();
        let socket = listener.socket.clone();
        assert!(socket.as_os_str().len() <= MAX_SOCKET_PATH);
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(asked(&socket, "own").await);
        assert!(!asked(&socket, "another").await);
        assert!(!asked(&socket, "").await);
        drop(listener);
        assert!(!socket.exists());
        assert!(!asked(&socket, "own").await, "the session is gone");
    }

    let early = Listener::start(&folder.0, Gate::default()).unwrap();
    assert!(!asked(&early.socket, "own").await, "no session yet");
}

#[tokio::test(start_paused = true)]
async fn a_check_that_never_answers_ends_without_a_yes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let folder = Folder::new();
    let listener = Listener::start(&folder.0, gate(|_| Box::pin(std::future::pending()))).unwrap();
    let mut stream = tokio::net::UnixStream::connect(&listener.socket)
        .await
        .unwrap();
    stream.write_all(b"own").await.unwrap();
    stream.shutdown().await.unwrap();
    let mut reply = Vec::new();
    let _ = stream.read_to_end(&mut reply).await;
    assert!(reply.is_empty(), "{reply:?}");
}

fn hooks(folder: &Folder) -> Value {
    let text = std::fs::read_to_string(folder.0.join("config/hooks.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn an_install_keeps_other_hooks_and_changes_nothing_twice() {
    use std::os::unix::fs::MetadataExt;
    let folder = Folder::new();
    folder.write("config/.migrated", "");
    let theirs = json!({"PreInvocation": [{"command": "./theirs.sh"}], "enabled": false});
    let path = folder.write("config/hooks.json", &json!({"theirs": theirs}).to_string());
    install(&folder.0, "/opt/it's conn/conn-server").unwrap();
    let written = hooks(&folder);
    assert_eq!(written["theirs"], theirs);
    assert_eq!(
        written[HOOK_NAME],
        json!({"PreInvocation": [{"type": "command", "timeout": HOOK_TIMEOUT_SECONDS,
            "command": "'/opt/it'\"'\"'s conn/conn-server' antigravity-goal-hook"}]})
    );
    let file = std::fs::metadata(&path).unwrap().ino();
    install(&folder.0, "/opt/it's conn/conn-server").unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().ino(),
        file,
        "written again"
    );
    // An update moved the server: its entry is replaced, not repeated.
    install(&folder.0, "/new/conn-server").unwrap();
    let moved = hooks(&folder);
    assert_eq!(moved.as_object().unwrap().len(), 2);
    assert_eq!(
        moved[HOOK_NAME]["PreInvocation"][0]["command"],
        "'/new/conn-server' antigravity-goal-hook"
    );
    assert_eq!(
        std::fs::read(folder.0.join("config/.migrated")).unwrap(),
        b""
    );
}

#[test]
fn an_install_leaves_a_file_it_cannot_read_alone_and_does_not_quote_it() {
    let folder = Folder::new();
    for text in [format!("{{\"key\": {SECRET}"), format!("[\"{SECRET}\"]")] {
        let path = folder.write("config/hooks.json", &text);
        let error = install(&folder.0, "/conn-server").unwrap_err();
        assert!(!format!("{error} {error:?}").contains(SECRET), "{error:?}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    }
}

#[test]
fn concurrent_installs_never_expose_or_lose_a_hook() {
    let folder = Folder::new();
    folder.write("config/hooks.json", r#"{"theirs": {"Stop": []}}"#);
    let running = std::sync::atomic::AtomicUsize::new(8);
    std::thread::scope(|scope| {
        for n in 0..8 {
            let (folder, running) = (&folder, &running);
            scope.spawn(move || {
                // Each server path differs, so every install writes.
                let result = install(&folder.0, &format!("/server-{n}"));
                running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                result.unwrap();
            });
        }
        while running.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            assert_eq!(hooks(&folder)["theirs"], json!({"Stop": []}));
        }
    });
    let last = hooks(&folder);
    assert_eq!(last.as_object().unwrap().len(), 2);
    let mut files: Vec<_> = std::fs::read_dir(folder.0.join("config"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    assert_eq!(files, [".conn-hooks.lock", "hooks.json"]);
}
