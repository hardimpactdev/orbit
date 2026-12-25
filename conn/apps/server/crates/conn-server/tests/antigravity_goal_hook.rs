//! `conn-server antigravity-goal-hook` as `agy` runs it: hook input on stdin, `agy`'s whole
//! environment, and a stand-in session on the socket.
#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Stdio};

const SECRET: &str = "synthetic-gemini-key-000";

/// The hook's stdout. It must exit 0 and say nothing else.
fn run(input: &str, socket: &Path) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_conn-server"))
        .arg("antigravity-goal-hook")
        .env("GEMINI_API_KEY", SECRET)
        .env("CONN_ANTIGRAVITY_GOAL_SOCKET", socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the hook");
    let mut stdin = child.stdin.take().expect("the hook's stdin");
    stdin.write_all(input.as_bytes()).expect("hook input");
    drop(stdin);
    let output = child.wait_with_output().expect("the hook's output");
    assert!(output.status.success(), "{}", output.status);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.is_empty(), "the hook said: {stderr}");
    String::from_utf8(output.stdout).expect("UTF-8")
}

#[test]
fn the_hook_ends_a_waiting_goal_and_otherwise_only_says_it_has_nothing_to_say() {
    let dir = std::env::temp_dir().join(format!("goal-hook-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("transcript.jsonl");
    std::fs::write(
        &transcript,
        include_str!("../../conn-provider-acp/testdata/antigravity/goal_block_transcript.jsonl"),
    )
    .unwrap();
    let input = serde_json::json!({"hookEventName": "PreInvocation", "conversationId": "c1",
        "transcriptPath": transcript})
    .to_string();

    let socket = dir.join("goal.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let session = std::thread::spawn(move || {
        // The last answer is no answer.
        for answer in [&b"1"[..], b"0", b"error", b""] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut asked = String::new();
            stream.read_to_string(&mut asked).unwrap();
            assert_eq!(asked, "c1");
            stream.write_all(answer).unwrap();
        }
    });
    assert_eq!(
        run(&input, &socket),
        r#"{"terminationBehavior":"terminate"}"#
    );
    for _ in 0..3 {
        assert_eq!(run(&input, &socket), "{}");
    }
    session.join().unwrap();

    assert_eq!(run(&input, &dir.join("missing.sock")), "{}");
    // Input that quotes a secret is not repeated either.
    assert_eq!(run(&format!("{{\"{SECRET}\""), &socket), "{}");
    std::fs::remove_dir_all(&dir).unwrap();
}
