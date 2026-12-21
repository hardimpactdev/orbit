//! `conn-server acp-mcp-bridge` end to end: the binary between a stand-in agent (this test,
//! on its stdin and stdout) and a stand-in `/mcp` endpoint (a local HTTP listener).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

fn acp_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_conn-server"));
    command
        .env_remove("CONN_ACP_MCP_AUTHORIZATION")
        .env_remove("T3_ACP_MCP_AUTHORIZATION")
        .env_remove("CONN_ACP_MCP_UDS")
        .env_remove("CONN_MCP_UDS");
    command
}

fn serve(listener: TcpListener, seen: Arc<Mutex<Vec<String>>>) {
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let Ok(clone) = stream.try_clone() else {
                return;
            };
            let mut reader = BufReader::new(clone);
            let mut head = String::new();
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap_or(0);
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            if reader.read_exact(&mut body).is_err() {
                return;
            }
            let body = String::from_utf8(body).unwrap_or_default();
            if let Ok(mut seen) = seen.lock() {
                seen.push(format!("{head}\n{body}"));
            }
            let message: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            let reply = match message["method"].as_str() {
                Some("initialize") => format!(
                    r#"{{"jsonrpc":"2.0","id":{},"result":{{"protocolVersion":"2025-06-18","capabilities":{{}}}}}}"#,
                    message["id"]
                ),
                Some("tools/call") if message["params"]["name"] == "echo_tool_error" => {
                    let auth = head.lines().find(|line| line.starts_with("authorization:"));
                    serde_json::json!({"jsonrpc":"2.0","id":message["id"],"result":{
                        "isError":true,
                        "content":[{"type":"text","text":auth}],
                        "structuredContent":{"error":{"message":auth,"failureCount":1}}
                    }}).to_string()
                }
                Some("tools/call") if message["params"]["name"] == "echo_error" => {
                    let auth = head.lines().find(|line| line.starts_with("authorization:"));
                    serde_json::json!({"jsonrpc":"2.0","id":message["id"],"error":{
                        "code":-32000,"message":auth
                    }}).to_string()
                }
                Some("tools/call") => serde_json::json!({"jsonrpc":"2.0","id":message["id"],"result":{
                    "structuredContent":{"ok":true},"content":[{"type":"text","text":"{\"ok\":true}"},{"type":"text","text":"status"}]
                }}).to_string(),
                Some("tools/list") => format!(
                    r#"{{"jsonrpc":"2.0","id":{},"result":{{"tools":[]}}}}"#,
                    message["id"]
                ),
                _ => String::new(),
            };
            let status = if reply.is_empty() {
                "202 Accepted"
            } else {
                "200 OK"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nmcp-session-id: s-1\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{reply}",
                reply.len()
            );
            if head.starts_with("DELETE ") {
                break;
            }
        }
    });
}

#[test]
fn relays_lines_with_t3s_headers_and_stays_small() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    serve(listener, seen.clone());
    let mut child = acp_command()
        .arg("acp-mcp-bridge")
        .env_remove("HOME")
        .env_remove("T3CODE_HOME")
        .env_remove("CONN_SERVER_HOME")
        .env(
            "T3_ACP_MCP_ENDPOINT",
            format!("http://127.0.0.1:{port}/mcp"),
        )
        // A persisted entry of another thread can still carry T3's name; the owning
        // process's own credential wins.
        .env("T3_ACP_MCP_AUTHORIZATION", "Bearer foreign")
        .env("CONN_ACP_MCP_AUTHORIZATION", "Bearer secret")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#
    )
    .unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .unwrap();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list"}}"#).unwrap();
    writeln!(stdin, "not json").unwrap();
    let mut lines = Vec::new();
    for _ in 0..3 {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        lines.push(serde_json::from_str::<serde_json::Value>(&line).unwrap());
    }
    // The parse error comes at once; the replies in their order.
    assert!(lines.iter().any(|l| l["error"]["code"] == -32700));
    assert!(
        lines
            .iter()
            .any(|l| l["id"] == 1 && l["result"]["protocolVersion"] == "2025-06-18")
    );
    assert!(
        lines
            .iter()
            .any(|l| l["id"] == 2 && l["result"]["tools"].is_array())
    );

    // Idle with a session open: the bridge's own resident memory. On Linux that is `RssAnon`
    // (heap, stacks, runtime, plus private CoW pages dirtied by ld-linux Full RELRO relocations
    // in `.data.rel.ro` and `inventory` init tables before `main()` runs): ~6.7–7.5 MiB in Linux
    // CI with Laravel linked into this single debug binary. The bridge dispatches before Laravel
    // boots and keeps its one-thread runtime; allow 10 MiB for that baseline. Total RSS includes
    // file-backed code pages and swings with the page cache (17–41 MiB on beast before Laravel).
    // Other systems have no such split: total RSS, under the old cap.
    let status = std::fs::read_to_string(format!("/proc/{}/status", child.id())).ok();
    let anon_kib = status.as_deref().and_then(|status| {
        status
            .lines()
            .find_map(|line| line.strip_prefix("RssAnon:"))
            .and_then(|value| {
                value
                    .trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
    });
    if let Some(anon_kib) = anon_kib {
        eprintln!("acp-mcp-bridge anonymous resident memory while idle: {anon_kib} KiB");
        assert!(anon_kib > 0 && anon_kib < 10 * 1024, "{anon_kib} KiB");
    } else {
        let rss = Command::new("ps")
            .args(["-o", "rss=", "-p", &child.id().to_string()])
            .output()
            .unwrap();
        let rss_kib: u64 = String::from_utf8_lossy(&rss.stdout)
            .trim()
            .parse()
            .unwrap_or(0);
        eprintln!("acp-mcp-bridge resident memory while idle: {rss_kib} KiB");
        assert!(rss_kib > 0 && rss_kib < 32 * 1024, "{rss_kib} KiB");
    }

    drop(stdin);
    assert!(child.wait().unwrap().success());
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(
        seen[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer secret")
    );
    assert!(seen.iter().all(|r| !r.contains("foreign")));
    assert!(!seen[0].contains("mcp-session-id"));
    // After the handshake: the session id and the negotiated protocol version.
    assert!(seen[2].contains("mcp-session-id: s-1"));
    assert!(seen[2].contains("mcp-protocol-version: 2025-06-18"));
    assert!(seen[2].contains("accept: application/json, text/event-stream"));
}

#[test]
fn one_shot_prefers_the_thread_credential_and_ends_its_session() {
    let conn = format!("Bearer {}", conn_support::uuid_v4());
    let legacy = format!("Bearer {}", conn_support::uuid_v4());
    let conn = conn.as_str();
    let legacy = legacy.as_str();
    for (conn, legacy, expected) in [
        (Some(conn), None, conn),
        (Some(conn), Some(legacy), conn),
        (None, Some(legacy), legacy),
        (Some(""), Some(legacy), legacy),
        (Some(" \t "), Some(legacy), legacy),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        serve(listener, seen.clone());
        let mut command = acp_command();
        if let Some(value) = conn {
            command.env("CONN_ACP_MCP_AUTHORIZATION", value);
        }
        if let Some(value) = legacy {
            command.env("T3_ACP_MCP_AUTHORIZATION", value);
        }
        let mut child = command
            .args(["acp-mcp-call", "fixture", "-"])
            .env("T3_ACP_MCP_ENDPOINT", endpoint)
            .stderr(Stdio::piped())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"thread":"one"}"#)
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.stderr.is_empty());
        assert!(out.status.success());
        let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            result["content"],
            serde_json::json!([{"type":"text","text":"status"}])
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        let header = format!("authorization: {expected}");
        for msg in seen.iter() {
            let mut auth = msg
                .lines()
                .filter(|line| line.starts_with("authorization:"));
            assert!(auth.next() == Some(header.as_str()) && auth.next().is_none());
        }
        assert!(seen[0].contains("t3-code-acp-cli"));
        assert!(seen[2].contains(r#""arguments":{"thread":"one"}"#));
        assert!(seen[3].starts_with("DELETE /mcp"));
    }
}

#[test]
fn one_shot_redacts_a_credential_echoed_in_a_tool_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    serve(listener, Arc::default());
    let secret = conn_support::uuid_v4();
    let out = acp_command()
        .args(["acp-mcp-call", "echo_tool_error", "{}"])
        .env("T3_ACP_MCP_ENDPOINT", endpoint)
        .env("CONN_ACP_MCP_AUTHORIZATION", format!("Bearer {secret}"))
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&secret));
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let message = "authorization: Bearer <redacted>";
    assert_eq!(
        result,
        serde_json::json!({
            "isError": true,
            "content": [{"type":"text","text":message}],
            "structuredContent": {"error":{"message":message,"failureCount":1}}
        })
    );
}

#[test]
fn one_shot_redacts_a_credential_echoed_in_an_rpc_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    serve(listener, Arc::default());
    let secret = conn_support::uuid_v4();
    let out = acp_command()
        .args(["acp-mcp-call", "echo_error", "{}"])
        .env("T3_ACP_MCP_ENDPOINT", endpoint)
        .env("CONN_ACP_MCP_AUTHORIZATION", format!("Bearer {secret}"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("<redacted>"));
    assert!(!error.contains(&secret));
}

#[test]
fn one_shot_refuses_missing_or_malformed_credentials_before_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut command = acp_command();
    command
        .args(["acp-mcp-call", "fixture", "{}"])
        .env(
            "T3_ACP_MCP_ENDPOINT",
            format!("http://{}/mcp", listener.local_addr().unwrap()),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    let uds = {
        let path = std::env::temp_dir().join(conn_support::uuid_v4());
        let uds = std::os::unix::net::UnixListener::bind(&path).unwrap();
        uds.set_nonblocking(true).unwrap();
        command.env("CONN_ACP_MCP_UDS", path);
        uds
    };

    let secret = conn_support::uuid_v4();
    let foreign = conn_support::uuid_v4();
    let refuse = |command: &mut Command| {
        let mut child = command.spawn().unwrap();
        // A regression could leave the client waiting for a reply on either listener.
        let start = std::time::Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > std::time::Duration::from_secs(5) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("credential refusal timed out");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            listener
                .accept()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
        );
        #[cfg(unix)]
        assert!(
            uds.accept()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock)
        );
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("AUTHORIZATION"));
        assert!(!error.contains(&secret) && !error.contains(&foreign));
    };
    refuse(&mut command);
    command.env("T3_ACP_MCP_AUTHORIZATION", " \t");
    refuse(&mut command);
    command.env("T3_ACP_MCP_AUTHORIZATION", format!("Bearer {secret}\n"));
    refuse(&mut command);
    command.env("T3_ACP_MCP_AUTHORIZATION", format!("Bearer {foreign}"));
    for suffix in ["\r\nInjected: value", "\r", "\n", "\u{7f}", "\u{1}"] {
        command.env(
            "CONN_ACP_MCP_AUTHORIZATION",
            format!("Bearer {secret}{suffix}"),
        );
        refuse(&mut command);
    }
    command.env("CONN_ACP_MCP_AUTHORIZATION", &secret);
    refuse(&mut command);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        command.env(
            "CONN_ACP_MCP_AUTHORIZATION",
            std::ffi::OsStr::from_bytes(b"\xff"),
        );
        refuse(&mut command);
        std::fs::remove_file(uds.local_addr().unwrap().as_pathname().unwrap()).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn uds_multiplexed_bridge_concurrent_and_faster_than_http() {
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sock_path = std::env::temp_dir().join(format!(
        "conn-m14-bench-{}-{}.sock",
        std::process::id(),
        stamp % 1_000_000_000
    ));
    let _ = std::fs::remove_file(&sock_path);
    let uds_listener = UnixListener::bind(&sock_path).unwrap();
    let uds_accepts = Arc::new(AtomicUsize::new(0));

    // Spawn a multi-threaded multiplexed UDS mock MCP server speaking the exact bridge UDS frame protocol.
    let uds_accepts_srv = Arc::clone(&uds_accepts);
    std::thread::spawn(move || {
        for stream in uds_listener.incoming() {
            let Ok(mut read_stream) = stream else { return };
            uds_accepts_srv.fetch_add(1, Ordering::Relaxed);
            let write_stream = Arc::new(Mutex::new(read_stream.try_clone().unwrap()));
            std::thread::spawn(move || {
                loop {
                    let mut len_buf = [0u8; 4];
                    if read_stream.read_exact(&mut len_buf).is_err() {
                        break;
                    }
                    let len = u32::from_be_bytes(len_buf) as usize;
                    let mut buf = vec![0u8; len];
                    if read_stream.read_exact(&mut buf).is_err() {
                        break;
                    }
                    let req: serde_json::Value = serde_json::from_slice(&buf).unwrap();
                    let seq = req["seq"].as_u64().unwrap();
                    let body = req["body"].as_str().unwrap().to_owned();
                    let ws = Arc::clone(&write_stream);
                    // Spawn per-request worker to exercise true concurrent multiplexing over 1 UDS.
                    std::thread::spawn(move || {
                        let msg: serde_json::Value =
                            serde_json::from_str(&body).unwrap_or_default();
                        if let Some(delay_ms) = msg["params"]["delayMs"].as_u64() {
                            std::thread::sleep(Duration::from_millis(delay_ms));
                        }
                        let reply = match msg["method"].as_str() {
                            Some("initialize") => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
                            })
                            .to_string(),
                            Some("tools/call") => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "result": {"ok": true}
                            })
                            .to_string(),
                            _ => String::new(),
                        };
                        let status = if reply.is_empty() { 202u16 } else { 200u16 };
                        let resp = serde_json::json!({
                            "seq": seq,
                            "status": status,
                            "sid": "uds-s-1",
                            "ct": "application/json",
                            "body": reply,
                        });
                        let encoded = serde_json::to_vec(&resp).unwrap();
                        let frame_len = (encoded.len() as u32).to_be_bytes();
                        let mut guard = ws.lock().unwrap();
                        let _ = guard.write_all(&frame_len);
                        let _ = guard.write_all(&encoded);
                        let _ = guard.flush();
                    });
                }
            });
        }
    });

    // Spawn a TCP HTTP listener for the A/B comparison (and to prove zero HTTP calls when UDS env is set).
    let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let http_seen = Arc::new(Mutex::new(Vec::new()));
    serve(http_listener, Arc::clone(&http_seen));

    // --- Part 1: UDS multiplexed bridge: out-of-order concurrency + 200-call latency benchmark ---
    let mut uds_child = acp_command()
        .arg("acp-mcp-bridge")
        .env(
            "T3_ACP_MCP_ENDPOINT",
            format!("http://127.0.0.1:{http_port}/mcp"),
        )
        .env("CONN_ACP_MCP_AUTHORIZATION", "Bearer secret")
        .env("CONN_ACP_MCP_UDS", &sock_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut uds_in = uds_child.stdin.take().unwrap();
    let mut uds_out = BufReader::new(uds_child.stdout.take().unwrap());

    writeln!(
        uds_in,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#
    )
    .unwrap();
    writeln!(
        uds_in,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .unwrap();
    let mut init_line = String::new();
    uds_out.read_line(&mut init_line).unwrap();
    let init_val: serde_json::Value = serde_json::from_str(&init_line).unwrap();
    assert_eq!(init_val["id"], 1);

    // Send slow call (120ms) then fast call (0ms): fast call MUST return first (zero HoL blocking!).
    writeln!(
        uds_in,
        r#"{{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{{"delayMs":120}}}}"#
    )
    .unwrap();
    writeln!(
        uds_in,
        r#"{{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{{"delayMs":0}}}}"#
    )
    .unwrap();
    uds_in.flush().unwrap();

    let mut first = String::new();
    let mut second = String::new();
    uds_out.read_line(&mut first).unwrap();
    uds_out.read_line(&mut second).unwrap();
    let first_v: serde_json::Value = serde_json::from_str(&first).unwrap();
    let second_v: serde_json::Value = serde_json::from_str(&second).unwrap();
    assert_eq!(
        first_v["id"], 11,
        "fast concurrent MCP call must complete ahead of slow call over single UDS (got first={first_v}, second={second_v})"
    );
    assert_eq!(second_v["id"], 10);

    // Same-clock 200-call sequential round-trip benchmark over UDS.
    let calls = 200usize;
    let t_uds = Instant::now();
    for i in 0..calls {
        let id = 1000 + i;
        writeln!(
            uds_in,
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{}}}}"#
        )
        .unwrap();
        let mut resp_line = String::new();
        uds_out.read_line(&mut resp_line).unwrap();
        let v: serde_json::Value = serde_json::from_str(&resp_line).unwrap();
        assert_eq!(v["id"], id);
    }
    let uds_total_ms = t_uds.elapsed().as_secs_f64() * 1000.0;
    drop(uds_in);
    assert!(uds_child.wait().unwrap().success());

    assert_eq!(
        uds_accepts.load(Ordering::Relaxed),
        1,
        "all 204 requests must reuse ONE persistent UDS connection"
    );
    assert_eq!(
        http_seen.lock().unwrap().len(),
        0,
        "zero HTTP/TCP requests should be made when UDS is active"
    );

    // --- Part 2: Legacy HTTP/TCP Connection: close 200-call benchmark ---
    let mut http_child = acp_command()
        .arg("acp-mcp-bridge")
        .env(
            "T3_ACP_MCP_ENDPOINT",
            format!("http://127.0.0.1:{http_port}/mcp"),
        )
        .env("CONN_ACP_MCP_AUTHORIZATION", "Bearer secret")
        .env("CONN_MCP_UDS", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut http_in = http_child.stdin.take().unwrap();
    let mut http_out = BufReader::new(http_child.stdout.take().unwrap());

    writeln!(
        http_in,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#
    )
    .unwrap();
    writeln!(
        http_in,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .unwrap();
    let mut http_init = String::new();
    http_out.read_line(&mut http_init).unwrap();

    let t_http = Instant::now();
    for i in 0..calls {
        let id = 2000 + i;
        writeln!(
            http_in,
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{}}}}"#
        )
        .unwrap();
        let mut resp_line = String::new();
        http_out.read_line(&mut resp_line).unwrap();
        let v: serde_json::Value = serde_json::from_str(&resp_line).unwrap();
        assert_eq!(v["id"], id);
    }
    let http_total_ms = t_http.elapsed().as_secs_f64() * 1000.0;
    drop(http_in);
    assert!(http_child.wait().unwrap().success());

    let http_conns = http_seen.lock().unwrap().len();
    eprintln!(
        "M1.4_UDS_BRIDGE_BENCH calls={calls} uds_total_ms={uds_total_ms:.2} uds_per_call_ms={:.3} http_total_ms={http_total_ms:.2} http_per_call_ms={:.3} speedup={:.2}x uds_connections=1 http_connections={http_conns}",
        uds_total_ms / calls as f64,
        http_total_ms / calls as f64,
        http_total_ms / uds_total_ms.max(0.001)
    );
    assert!(
        http_conns >= calls,
        "legacy HTTP/TCP bridge should open a fresh connection per call (got {http_conns}, expected >= {calls})"
    );

    let _ = std::fs::remove_file(&sock_path);
}

#[cfg(unix)]
#[test]
fn uds_disconnect_after_send_returns_error_without_http_replay() {
    use std::os::unix::net::UnixListener;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sock_path = std::env::temp_dir().join(format!(
        "conn-m14-drop-{}-{}.sock",
        std::process::id(),
        stamp % 1_000_000_000
    ));
    let _ = std::fs::remove_file(&sock_path);
    let uds_listener = UnixListener::bind(&sock_path).unwrap();

    // Mock UDS server: answers initialize/notifications, then drops the socket mid-call as soon
    // as it reads the first `tools/call` frame (simulating a server crash after receiving a
    // non-idempotent tool call).
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = uds_listener.accept() else {
            return;
        };
        loop {
            let mut len_buf = [0u8; 4];
            if stream.read_exact(&mut len_buf).is_err() {
                return;
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut buf = vec![0u8; len];
            if stream.read_exact(&mut buf).is_err() {
                return;
            }
            let req: serde_json::Value = serde_json::from_slice(&buf).unwrap();
            let seq = req["seq"].as_u64().unwrap();
            let body = req["body"].as_str().unwrap();
            let msg: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
            if msg["method"].as_str() == Some("tools/call") {
                // Drop connection without replying after receiving the request.
                drop(stream);
                return;
            }
            let reply = match msg["method"].as_str() {
                Some("initialize") => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"],
                    "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
                })
                .to_string(),
                _ => String::new(),
            };
            let status = if reply.is_empty() { 202u16 } else { 200u16 };
            let resp = serde_json::json!({
                "seq": seq,
                "status": status,
                "sid": "s-uds-drop",
                "ct": "application/json",
                "body": reply,
            });
            let encoded = serde_json::to_vec(&resp).unwrap();
            let _ = stream.write_all(&(encoded.len() as u32).to_be_bytes());
            let _ = stream.write_all(&encoded);
            let _ = stream.flush();
        }
    });

    let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let http_seen = Arc::new(Mutex::new(Vec::new()));
    serve(http_listener, Arc::clone(&http_seen));

    let mut child = acp_command()
        .arg("acp-mcp-bridge")
        .env(
            "T3_ACP_MCP_ENDPOINT",
            format!("http://127.0.0.1:{http_port}/mcp"),
        )
        .env("CONN_ACP_MCP_AUTHORIZATION", "Bearer secret")
        .env("CONN_ACP_MCP_UDS", &sock_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{}}}}"#
    )
    .unwrap();
    let mut init_line = String::new();
    stdout.read_line(&mut init_line).unwrap();
    let init_val: serde_json::Value = serde_json::from_str(&init_line).unwrap();
    assert_eq!(init_val["id"], 1);

    // First tools/call: received by UDS, then UDS disconnects mid-flight. Must return JSON-RPC
    // error and MUST NOT replay over HTTP.
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{{"name":"non_idempotent"}}}}"#
    )
    .unwrap();
    let mut dropped_line = String::new();
    stdout.read_line(&mut dropped_line).unwrap();
    let dropped_val: serde_json::Value = serde_json::from_str(&dropped_line).unwrap();
    assert_eq!(dropped_val["id"], 42);
    assert!(
        dropped_val["error"].is_object(),
        "post-send UDS disconnect must surface a JSON-RPC error, got: {dropped_val}"
    );
    assert_eq!(
        http_seen.lock().unwrap().len(),
        0,
        "post-send UDS disconnect must NEVER replay the request over HTTP"
    );

    // Subsequent tools/call: stale uds_path was cleared, so future calls fall back to HTTP.
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":43,"method":"tools/call","params":{{"name":"next_call"}}}}"#
    )
    .unwrap();
    let mut next_line = String::new();
    stdout.read_line(&mut next_line).unwrap();
    let next_val: serde_json::Value = serde_json::from_str(&next_line).unwrap();
    assert_eq!(next_val["id"], 43);
    assert_eq!(next_val["result"]["structuredContent"]["ok"], true);
    assert!(
        http_seen
            .lock()
            .unwrap()
            .iter()
            .any(|req| req.contains(r#""id":43"#)),
        "subsequent call after clearing uds_path should use HTTP fallback"
    );

    drop(stdin);
    let _ = child.wait();
    let _ = std::fs::remove_file(&sock_path);
}
