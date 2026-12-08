use std::{
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::{Body, Bytes, to_bytes},
    extract::{Query, Request, State},
    http::{StatusCode, Version, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{net::UnixListener, task::JoinHandle};

use super::{FileKind, SYSTEMD, old_units, run};
use crate::project_import::Plan;

const ENTRIES: &[(&str, FileKind, &str)] = &[
    ("t3.service", FileKind::File, "file"),
    ("t3.service.d", FileKind::Directory, "directory"),
    ("syslog.service", FileKind::Symlink, "symlink"),
    ("multi-user.target.wants", FileKind::Directory, "directory"),
    ("timers.target.d", FileKind::Directory, "directory"),
    ("orbit-mail-1025.socket", FileKind::File, "file"),
    ("ctrl-alt-del.target", FileKind::Symlink, "symlink"),
];

#[test]
fn old_unit_selection_preserves_image_links_and_unrelated_dropins() {
    let entries: Vec<_> = ENTRIES
        .iter()
        .map(|(name, kind, _)| ((*name).into(), *kind))
        .collect();
    let (units, dropins) = old_units(&entries);
    assert_eq!(units, ["orbit-mail-1025.socket", "t3.service"]);
    assert_eq!(dropins, ["t3.service.d"]);
}

fn plan() -> Plan {
    serde_json::from_value(json!({"read_at":"2026-12-08T10:00:00Z","projects":[
        {
            "slug":"dlf","project":{"slug":"dlf","name":"DLF","type":"laravel-app"},
            "setup_steps":[],"dev_deploy_steps":[],"processes":[],"gaps":[],
            "default":{"mode":"adopt","old_instance_id":27,"seed_commit":"123abc","snapshot":"seed-123abc","domains":[]}
        },
        {
            "slug":"other","project":{"slug":"other","name":"Other","type":"laravel-app"},
            "setup_steps":[],"dev_deploy_steps":[],"processes":[],"gaps":[],
            "default":{"mode":"fresh","domains":[]}
        }
    ]})).unwrap()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Failure {
    None,
    Copy,
    Archive,
    Cleanup,
}

#[derive(Clone)]
struct Incus {
    state: Arc<Mutex<Calls>>,
    failure: Failure,
}

#[derive(Default)]
struct Calls {
    staging: String,
    changes: Vec<String>,
}

#[derive(Deserialize)]
struct Params {
    project: Option<String>,
    path: Option<String>,
    timeout: Option<u64>,
}

async fn socket(path: &Path, failure: Failure) -> (Arc<Mutex<Calls>>, JoinHandle<()>) {
    let listener = UnixListener::bind(path).unwrap();
    let state = Arc::new(Mutex::new(Calls::default()));
    let router = Router::new().fallback(serve).with_state(Incus {
        state: state.clone(),
        failure,
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (state, server)
}

async fn serve(State(incus): State<Incus>, request: Request) -> Response {
    let Query(params) = Query::<Params>::try_from_uri(request.uri()).unwrap();
    let (request, body) = request.into_parts();
    let body = to_bytes(body, 4096).await.unwrap();
    let method = request.method.as_str();
    let path = request.uri.path();
    let mut calls = incus.state.lock().unwrap();
    let root = json!({"type":"disk","path":"/","pool":"orbit-tasks"});
    if path == "/1.0/instances/instance-27/snapshots/seed-123abc" {
        assert_eq!(method, "GET");
        assert_eq!(params.project.as_deref(), Some("orbit-instances"));
        return sync(
            json!({"expanded_devices":{"root":{"type":"disk","path":"/","pool":"orbit-instances"}}}),
        );
    }
    if let Some(operation) = path
        .strip_prefix("/1.0/operations/")
        .and_then(|op| op.strip_suffix("/wait"))
    {
        assert_eq!(method, "GET");
        assert!(params.timeout.unwrap() > 0);
        calls.changes.push(format!("wait {operation}"));
        let failed = (operation == "copy" && incus.failure == Failure::Copy)
            || (operation == "delete" && incus.failure == Failure::Cleanup);
        return sync(if failed {
            json!({"status_code":400,"status":"Failure","err":"fixture operation failed"})
        } else {
            json!({"status_code":200,"status":"Success"})
        });
    }
    assert_eq!(params.project.as_deref(), Some("default"));
    if path == "/1.0/instances" {
        assert_eq!(method, "POST");
        let body: Value = serde_json::from_slice(&body).unwrap();
        let name = body["name"].as_str().unwrap();
        assert!(name.starts_with("orbit-import-"));
        assert_eq!(body["profiles"], json!([]));
        assert_eq!(body["devices"], json!({"root":root}));
        assert_eq!(
            body["source"],
            json!({
                "type":"copy","source":"instance-27/seed-123abc","project":"orbit-instances","instance_only":true
            })
        );
        calls.staging = name.to_owned();
        calls.changes.push("copy".into());
        return operation("copy");
    }
    let instance = format!("/1.0/instances/{}", calls.staging);
    let endpoint = path
        .strip_prefix(&instance)
        .expect("all non-source requests target staging");
    match (method, endpoint) {
        ("GET", "") => (
            [(header::ETAG, "\"revision\"")],
            sync(json!({
                "profiles":[],"config":{"user.note":"kept"},
                "devices":{"root":root,"eth0":{"type":"nic"},"runtime":{"type":"disk","path":"/opt/orbit-runtime"}}
            })),
        ).into_response(),
        ("PUT", "") => {
            assert_eq!(request.headers[header::IF_MATCH], "\"revision\"");
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body, json!({"profiles":[],"config":{"user.note":"kept"},"devices":{"root":root}}));
            calls.changes.push("strip devices".into());
            operation("devices")
        }
        ("GET", "/files") => {
            let names: Vec<_> = match params.path.as_deref().unwrap() {
                SYSTEMD => ENTRIES.iter().map(|(name, _, _)| *name).collect(),
                "/etc/systemd/system/t3.service.d" => vec!["override.conf"],
                "/etc/systemd/system/multi-user.target.wants" => vec!["t3.service", "networkd.service"],
                other => panic!("unexpected directory {other}"),
            };
            ([("x-incus-type", "directory")], sync(json!(names))).into_response()
        }
        ("HEAD", "/files") => {
            let file = params.path.as_deref().unwrap().strip_prefix("/etc/systemd/system/").unwrap();
            let (_, _, kind) = ENTRIES.iter().find(|(name, _, _)| *name == file).unwrap();
            ([("x-incus-type", *kind), ("x-incus-uid", "0"), ("x-incus-gid", "0"), ("x-incus-mode", "0644")], StatusCode::OK).into_response()
        }
        ("DELETE", "/files") => {
            calls.changes.push(format!("remove {}", params.path.unwrap()));
            sync(Value::Null)
        }
        ("POST", "/backups") => {
            assert_eq!(request.version, Version::HTTP_11);
            assert_eq!(request.headers[header::ACCEPT], "application/octet-stream");
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({
                "instance_only":true,"compression_algorithm":"zstd","optimized_storage":false
            }));
            calls.changes.push("archive".into());
            if incus.failure == Failure::Archive {
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            } else {
                let body = futures::stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"archive ")), Ok(Bytes::from_static(b"bytes"))]);
                ([(header::CONTENT_TYPE, "application/octet-stream")], Body::from_stream(body)).into_response()
            }
        }
        ("DELETE", "") => {
            calls.changes.push("delete".into());
            operation("delete")
        }
        _ => panic!("unexpected {method} {path}"),
    }
}

fn sync(metadata: Value) -> Response {
    Json(json!({"type":"sync","metadata":metadata})).into_response()
}

fn operation(name: &str) -> Response {
    (
        StatusCode::ACCEPTED,
        Json(json!({"type":"async","operation":format!("/1.0/operations/{name}")})),
    )
        .into_response()
}

async fn export(path: &Path, socket: &Path, only: Vec<String>) -> anyhow::Result<()> {
    let archives = path.to_owned();
    let socket = socket.to_str().unwrap().to_owned();
    tokio::task::spawn_blocking(move || run(&plan(), &archives, &only, &socket))
        .await
        .unwrap()
}

#[tokio::test]
async fn export_copies_only_selected_adopted_seeds_and_cleans_the_staging_copy() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("incus.sock");
    let archives = temp.path().join("archives");
    export(&archives, &path, vec!["other".into()])
        .await
        .unwrap();
    assert!(!archives.exists());

    let (calls, server) = socket(&path, Failure::None).await;
    export(&archives, &path, vec![]).await.unwrap();
    server.abort();
    let archive = archives.join("dlf.tar.zst");
    assert_eq!(std::fs::read(&archive).unwrap(), b"archive bytes");
    assert_eq!(
        std::fs::metadata(archive).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&archives).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(!archives.join("other.tar.zst").exists());
    assert_eq!(
        calls.lock().unwrap().changes,
        [
            "copy",
            "wait copy",
            "strip devices",
            "wait devices",
            "remove /etc/systemd/system/t3.service.d/override.conf",
            "remove /etc/systemd/system/t3.service.d",
            "remove /etc/systemd/system/multi-user.target.wants/t3.service",
            "remove /etc/systemd/system/orbit-mail-1025.socket",
            "remove /etc/systemd/system/t3.service",
            "archive",
            "delete",
            "wait delete",
        ]
    );
}

#[tokio::test]
async fn export_cleans_failed_staging_and_keeps_previous_archive() {
    for (failure, detail) in [
        (Failure::Copy, "copy source snapshot"),
        (Failure::Archive, "export staging container"),
        (Failure::Cleanup, "delete staging container"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("incus.sock");
        let archives = temp.path().join("archives");
        std::fs::create_dir(&archives).unwrap();
        let archive = archives.join("dlf.tar.zst");
        std::fs::write(&archive, "previous complete archive").unwrap();
        let (calls, server) = socket(&path, failure).await;

        let error = export(&archives, &path, vec![]).await.unwrap_err();
        server.abort();
        assert!(format!("{error:#}").contains(detail), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(archive).unwrap(),
            "previous complete archive"
        );
        assert_eq!(std::fs::read_dir(archives).unwrap().count(), 1);
        assert!(
            calls
                .lock()
                .unwrap()
                .changes
                .ends_with(&["delete".into(), "wait delete".into()])
        );
    }
}
