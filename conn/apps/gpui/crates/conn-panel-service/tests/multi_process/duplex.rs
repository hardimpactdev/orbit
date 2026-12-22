//! The split, full-duplex client and the service's lifecycle log, against real service daemons.

use super::relays::{bridged, call_later};
use super::{
    ClientError, PanelServiceClient, RequestId, ServiceToShell, ShellToService, attach, config,
    connect, create, options, scratch, shutdown, wait_gone,
};
use conn_panel_service::client::SplitClient;
use conn_panel_service_proto::{ForwardKind, ForwardOutcome};
use serde_json::json;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Reads every message on a thread of its own until the connection ends.
fn read_all(
    mut reader: conn_panel_service::client::ClientReader,
) -> (
    mpsc::Receiver<ServiceToShell>,
    std::thread::JoinHandle<ClientError>,
) {
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        loop {
            match reader.recv() {
                Ok(message) => {
                    if tx.send(message).is_err() {
                        return ClientError::Disconnected;
                    }
                }
                Err(err) => return err,
            }
        }
    });
    (rx, thread)
}

pub(super) fn the_lifecycle_log_is_private_bounded_and_names_no_secret() {
    let dir = scratch();
    let logs = dir.path().join("logs");
    std::fs::create_dir(&logs).expect("logs");
    let log = logs.join("panel-service.log");
    // A log past its bound starts over when the next service opens it.
    std::fs::write(&log, vec![b'x'; 300 * 1024]).expect("old log");
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    let mut options = options(dir.path());
    options.log_file = Some(log.clone());
    options.disconnect_grace = Some(Duration::from_millis(300));

    let mut first = connect(&options);
    let pid = first.service_pid();
    let session = create(&mut first, config(None));
    // The shell goes; its session's grace runs out.
    drop(first);
    std::thread::sleep(Duration::from_millis(1200));
    let second = connect(&options);
    assert_eq!(second.service_pid(), pid, "the same service");
    // A third shell supersedes the second.
    let third = connect(&options);
    drop(second);
    shutdown(third);
    wait_gone(pid, Duration::from_secs(10));

    let text = std::fs::read_to_string(&log).expect("log");
    assert!(!text.contains("xxxx"), "the old log started over");
    let events: Vec<&str> = text
        .lines()
        .map(|line| line.split_once(' ').expect("timestamp").1)
        .collect();
    let expected = [
        format!("starting pid={pid} channel=dev"),
        "shell_attached generation=1".to_owned(),
        "shell_lost generation=1 reason=reader_ended error=disconnected".to_owned(),
        format!("session_expired session_id={}", session.session_id.0),
        "shell_attached generation=2".to_owned(),
        "shell_attached generation=3".to_owned(),
        "exiting reason=shutdown_requested".to_owned(),
    ];
    let mut at = 0;
    for event in &events {
        if at < expected.len() && event.starts_with(expected[at].as_str()) {
            at += 1;
        }
    }
    assert_eq!(at, expected.len(), "every event, in order: {text}");
    assert!(
        events.contains(&"shell_lost generation=2 reason=superseded error=none"),
        "{text}"
    );
    for secret in [
        session.bearer_token.as_str(),
        "127.0.0.1",
        "http",
        "Bearer",
        "/",
    ] {
        assert!(!text.contains(secret), "{secret:?} leaked: {text}");
    }
    let mode = std::fs::metadata(&log).expect("meta").permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "private to this user");
}

pub(super) fn the_lifecycle_log_never_follows_a_symlink_or_makes_its_folder() {
    let dir = scratch();
    let logs = dir.path().join("logs");
    std::fs::create_dir(&logs).expect("logs");
    let target = dir.path().join("elsewhere.log");
    std::fs::write(&target, b"keep").expect("target");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    let link = logs.join("panel-service.log");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");
    let mut options = options(dir.path());
    options.log_file = Some(link.clone());
    // The service runs without a log rather than write through the link.
    let mut client = connect(&options);
    create(&mut client, config(None));
    shutdown(client);
    assert_eq!(
        std::fs::read(&target).expect("target"),
        b"keep",
        "untouched"
    );
    assert!(
        std::fs::symlink_metadata(&link)
            .expect("link")
            .file_type()
            .is_symlink(),
        "still the link"
    );

    let missing = dir.path().join("missing");
    let mut options = super::options(dir.path());
    options.log_file = Some(missing.join("panel-service.log"));
    let client = connect(&options);
    shutdown(client);
    assert!(!missing.exists(), "its folder is never made");
}

pub(super) fn a_split_client_carries_fragmented_traffic_both_ways_then_detaches() {
    let dir = scratch();
    let options = options(dir.path());
    let mut client = connect(&options);
    let pid = client.service_pid();
    let session = create(&mut client, bridged("u1"));
    let SplitClient {
        reader,
        mut writer,
        control,
    } = client.split().expect("split");
    assert_eq!(control.service_pid(), pid, "the control names the service");
    let (messages, reading) = read_all(reader);

    // Multi-frame forwards (near the 4 MiB request cap, chunked) arrive while commands go out,
    // and multi-frame replies (5 MiB, chunked) go back between them.
    let blob = "b".repeat(4 * 1024 * 1024 - 128);
    let answer = "r".repeat(5 * 1024 * 1024);
    let pages: Vec<_> = (0..3)
        .map(|page| {
            let call = json!({
                "method": "pullRequests.list",
                "payload": { "blob": blob, "page": page },
            });
            call_later(&session, "POST", "/conn/rpc", call)
        })
        .collect();
    let commands = 200u64;
    for index in 0..commands {
        writer
            .send(&ShellToService::AttachSession {
                request_id: RequestId(1000 + index),
                session_id: session.session_id,
                config: None,
            })
            .expect("send");
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut attached = Vec::new();
    let mut forwarded = 0;
    while attached.len() < 200 || forwarded < 3 {
        let left = deadline.saturating_duration_since(Instant::now());
        match messages.recv_timeout(left) {
            Ok(ServiceToShell::SessionAttached { request_id, .. }) => attached.push(request_id.0),
            Ok(ServiceToShell::ForwardRequest {
                forward_id,
                request: ForwardKind::Rpc { payload, .. },
                ..
            }) => {
                assert_eq!(
                    payload["blob"].as_str().map(str::len),
                    Some(blob.len()),
                    "the whole request"
                );
                writer
                    .send(&ShellToService::ForwardReply {
                        forward_id,
                        outcome: ForwardOutcome::Ok {
                            result: json!({ "blob": answer, "page": payload["page"] }),
                        },
                    })
                    .expect("reply");
                forwarded += 1;
            }
            Ok(other) => panic!("unexpected: {other:?}"),
            Err(err) => panic!(
                "only {} answers and {forwarded} forwards: {err}",
                attached.len()
            ),
        }
    }
    for (index, page) in pages.into_iter().enumerate() {
        let (status, body) = page.join().expect("page");
        assert_eq!(status, 200, "the page is answered");
        assert_eq!(body["ok"], true, "{index}");
        assert_eq!(body["result"]["page"], index, "its own answer");
        assert_eq!(
            body["result"]["blob"].as_str().map(str::len),
            Some(answer.len()),
            "the whole reply"
        );
    }
    assert_eq!(
        attached,
        (1000..1000 + commands).collect::<Vec<_>>(),
        "every answer, in order"
    );

    // Detach: closing the connection ends a blocked read at once; the service runs on.
    let started = Instant::now();
    control.disconnect();
    assert!(
        matches!(reading.join().expect("reader"), ClientError::Disconnected),
        "the blocked read ended"
    );
    assert!(started.elapsed() < Duration::from_secs(1), "at once");
    assert!(
        writer.send(&ShellToService::ShutdownService).is_err(),
        "the writer's connection is closed too"
    );
    drop(control);
    let mut next = connect(&options);
    assert_eq!(next.service_pid(), pid, "the service kept running");
    attach(&mut next, session.session_id);
    shutdown(next);
}

pub(super) fn a_split_client_shuts_the_service_down() {
    let dir = scratch();
    let mut client: PanelServiceClient = connect(&options(dir.path()));
    let pid = client.service_pid();
    create(&mut client, config(None));
    let SplitClient {
        reader,
        mut writer,
        control,
    } = client.split().expect("split");
    let (messages, reading) = read_all(reader);
    writer
        .send(&ShellToService::ShutdownService)
        .expect("ShutdownService");
    assert_eq!(
        messages.recv_timeout(Duration::from_secs(15)),
        Ok(ServiceToShell::ServiceExiting),
        "the service answers"
    );
    assert!(
        matches!(reading.join().expect("reader"), ClientError::Disconnected),
        "then the stream ends"
    );
    control.wait_exit().expect("exited");
    wait_gone(pid, Duration::from_secs(1));
}
