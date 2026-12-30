use super::*;

#[test]
fn docker_start_failures_keep_a_safe_cause_and_http_status_after_rollback() {
    for (message, code) in [
        (
            "failed to bind port: address already in use",
            "docker.port_in_use",
        ),
        ("error mounting a secret path", "docker.mount_invalid"),
        (
            "could not select device driver \"cdi\" with capabilities: []",
            "docker.cdi_unavailable",
        ),
        ("other daemon failure", "docker.start_failed"),
    ] {
        let error = container_error(
            Error::DockerResponseServerError {
                status_code: 500,
                message: format!("{message}: sensitive daemon detail"),
            },
            "docker.start_failed",
        );
        let restored = Failure {
            previous: Previous::Restored,
            ..error
        };
        assert!(
            restored
                .to_string()
                .starts_with(&format!("{code} (HTTP 500)"))
        );
        assert!(!restored.to_string().contains("sensitive"));
    }
}

#[tokio::test]
async fn removal_uses_the_inspected_id() {
    use tokio::io::AsyncReadExt as _;
    let dir = tempfile::tempdir().expect("socket directory");
    let socket = dir.path().join("docker.sock");
    let server = tokio::net::UnixListener::bind(&socket).expect("listen");
    let id = "a".repeat(64);
    let path = format!("/containers/{id}?");
    let daemon = tokio::spawn(async move {
        let (mut stream, _) = server.accept().await.expect("connection");
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.expect("request"));
        }
        let request = String::from_utf8(request).expect("HTTP request");
        assert!(request.starts_with("DELETE "));
        assert!(request.contains(&path));
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            .await
            .expect("respond");
    });
    let client = Client::new(
        socket.to_str().expect("socket path"),
        Duration::from_secs(2),
    )
    .expect("client");
    assert!(
        client
            .remove(&ContainerMeta {
                id,
                ..Default::default()
            })
            .await
            .expect("remove")
    );
    daemon.await.expect("daemon");
}

#[test]
fn creates_a_typed_mount_and_published_port() {
    let body = create_body(Spec {
        image: "example".into(),
        mounts: vec![Mount {
            kind: MountKind::Volume,
            source: "data".into(),
            target: "/data".into(),
            read_only: true,
        }],
        ports: vec![Port {
            host_ip: "127.0.0.1".parse().expect("loopback"),
            host_port: 8080,
            container_port: 80,
        }],
        restart: Restart::UnlessStopped,
        ..Default::default()
    })
    .expect("container spec");
    let wire = serde_json::to_value(body).expect("Docker request JSON");
    assert_eq!(wire["HostConfig"]["Mounts"][0]["ReadOnly"], true);
    assert_eq!(
        wire["HostConfig"]["PortBindings"]["80/tcp"][0]["HostPort"],
        "8080"
    );
    assert_eq!(
        wire["HostConfig"]["RestartPolicy"]["Name"],
        "unless-stopped"
    );
}

#[test]
fn confined_process_requests_its_hook_and_resolver_and_drops_raw_network_access() {
    let grants = serde_json::json!([{"destination":"10.44.0.1","protocol":"udp","port":53}]);
    let spec = Spec {
        process_egress: Some((
            "orbit.dev/orbit=egress".into(),
            serde_json::from_value(grants.clone()).unwrap(),
        )),
        ..Default::default()
    };
    let host = create_body(spec).unwrap().host_config.unwrap();
    assert_eq!(host.dns.unwrap(), ["10.44.0.1"]);
    assert_eq!(host.cap_drop.unwrap(), ["NET_RAW", "NET_ADMIN"]);
    assert_eq!(
        host.device_requests.unwrap()[0]
            .device_ids
            .as_ref()
            .unwrap(),
        &["orbit.dev/orbit=egress"]
    );
    let stored = host.annotations.unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&stored[orbit_proto::docker::EGRESS_ANNOTATION])
            .unwrap(),
        grants
    );
    assert!(
        create_body(Spec::default())
            .unwrap()
            .host_config
            .unwrap()
            .device_requests
            .is_none()
    );
}

#[test]
fn healthcheck_command_overrides_docker_test_while_inheriting_image_timing() {
    let body = create_body(Spec {
        image: "ghcr.io/google/cadvisor@sha256:763aecf1c32c2be8a1a75f9abfc2fc461005c9dbbaa39cb356b354aac1296dbe".into(),
        command: Some(vec![
            "--listen_ip=10.44.0.3".into(),
            "--port=19102".into(),
            "--enable_metrics=cpu,memory".into(),
            "--store_container_labels=false".into(),
            "--docker_only=true".into(),
        ]),
        host_network: true,
        host_inspection: Some(HostInspection::Cgroups),
        restart: Restart::UnlessStopped,
        healthcheck_command: Some(vec![
            "wget".into(),
            "-q".into(),
            "-O".into(),
            "/dev/null".into(),
            "http://10.44.0.3:19102/healthz".into(),
        ]),
        ..Default::default()
    })
    .expect("cadvisor container spec");
    let wire = serde_json::to_value(body).expect("Docker request JSON");
    assert_eq!(
        wire["Cmd"],
        serde_json::json!([
            "--listen_ip=10.44.0.3",
            "--port=19102",
            "--enable_metrics=cpu,memory",
            "--store_container_labels=false",
            "--docker_only=true"
        ])
    );
    assert_eq!(
        wire["Healthcheck"],
        serde_json::json!({
            "Test": [
                "CMD",
                "wget",
                "-q",
                "-O",
                "/dev/null",
                "http://10.44.0.3:19102/healthz"
            ]
        })
    );
    assert_eq!(wire["HostConfig"]["NetworkMode"], "host");
    assert_eq!(wire["HostConfig"]["CgroupnsMode"], "host");

    let plain = serde_json::to_value(create_body(Spec::default()).expect("plain spec"))
        .expect("plain JSON");
    assert!(plain.get("Healthcheck").is_none(), "{plain}");

    for bad in [
        vec![],
        vec!["../wget".into()],
        vec!["wget".into(), "bad\narg".into()],
    ] {
        let error = create_body(Spec {
            healthcheck_command: Some(bad),
            ..Default::default()
        })
        .expect_err("invalid healthcheck command should be refused");
        assert_eq!(error.code, "docker.input_invalid");
    }
}

#[tokio::test]
async fn published_reads_the_live_bindings_of_running_containers() {
    use tokio::io::AsyncReadExt as _;
    let dir = tempfile::tempdir().expect("socket directory");
    let socket = dir.path().join("docker.sock");
    let server = tokio::net::UnixListener::bind(&socket).expect("listen");
    let body = serde_json::json!([
        {
            "Id": "a", "Names": ["/web/db", "/db"], "Image": "postgres:18",
            "Command": "postgres -c password=synthetic", "Labels": {"token": "synthetic"},
            "Ports": [
                {"IP": "192.0.2.10", "PrivatePort": 5432, "PublicPort": 15432, "Type": "tcp"},
                {"IP": "::", "PrivatePort": 53, "PublicPort": 5353, "Type": "udp"},
                {"PrivatePort": 9000, "Type": "tcp"},
                {"IP": "0.0.0.0", "PrivatePort": 36412, "PublicPort": 36412, "Type": "sctp"}
            ]
        },
        {"Id": "b", "Names": ["/idle"], "Image": "idle", "Ports": []}
    ])
    .to_string();
    let daemon = tokio::spawn(async move {
        let (mut stream, _) = server.accept().await.expect("connection");
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.expect("request"));
        }
        let request = String::from_utf8(request).expect("HTTP request");
        assert!(request.starts_with("GET ") && request.contains("/containers/json"));
        assert!(!request.contains("all=true"), "{request}");
        let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n";
        stream
            .write_all(format!("{head}Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes())
            .await
            .expect("respond");
    });
    let client = Client::new(
        socket.to_str().expect("socket path"),
        Duration::from_secs(2),
    )
    .expect("client");
    let port = |address: &str, host_port, container_port, protocol| PublishedPort {
        name: "db".into(),
        image: "postgres:18".into(),
        host_address: address.parse().expect("address"),
        host_port,
        container_port,
        protocol,
    };
    assert_eq!(
        client.published().await.expect("published ports"),
        [
            port("192.0.2.10", 15432, 5432, Protocol::Tcp),
            port("::", 5353, 53, Protocol::Udp),
        ]
    );
    daemon.await.expect("daemon");
}

#[test]
fn a_command_becomes_cmd_word_for_word_and_leaves_the_entrypoint_to_the_image() {
    let command = ["serve", "--name=a b", "", "$HOME; `id`"];
    let wire = |command: Option<Vec<String>>| {
        serde_json::to_value(
            create_body(Spec {
                command,
                ..Default::default()
            })
            .expect("container spec"),
        )
        .expect("Docker request JSON")
    };
    let body = wire(Some(command.map(String::from).to_vec()));
    assert_eq!(body["Cmd"], serde_json::json!(command));
    assert!(body.get("Entrypoint").is_none(), "{body}");
    assert!(wire(None).get("Cmd").is_none());
}

/// One container of [`Daemon`]: its ID, name, state and the body it was created with.
#[derive(Clone, Debug, PartialEq)]
struct Held {
    id: String,
    name: String,
    status: &'static str,
    body: serde_json::Value,
}

/// A Docker daemon that holds its containers in memory. A container whose `Cmd` starts with `broken` does not start.
#[derive(Default)]
struct Daemon(Vec<Held>);

impl Daemon {
    fn answer(
        &mut self,
        method: &str,
        target: &str,
        body: &[u8],
    ) -> (u16, Option<serde_json::Value>) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        // Without the API version the client puts in front.
        let path = &path[path.find("/containers/").expect("a container request")..];
        let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let name = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("name="))
            .unwrap_or_default();
        if (method, parts[1]) == ("POST", "create") {
            let id = format!("{:064x}", self.0.len() + 10);
            self.0.push(Held {
                id: id.clone(),
                name: name.into(),
                status: "created",
                body: serde_json::from_slice(body).expect("create body"),
            });
            return (201, Some(serde_json::json!({"Id": id, "Warnings": []})));
        }
        let Some(at) = self
            .0
            .iter()
            .position(|held| held.id == parts[1] || held.name == parts[1])
        else {
            return (
                404,
                Some(serde_json::json!({"message": "no such container"})),
            );
        };
        let held = &mut self.0[at];
        match (method, parts.get(2).copied()) {
            ("GET", Some("json")) => {
                let found = serde_json::json!({
                    "Id": held.id,
                    "State": {"Status": held.status},
                    "Config": {"Image": held.body["Image"], "Labels": held.body["Labels"], "Cmd": held.body["Cmd"]},
                });
                return (200, Some(found));
            }
            ("POST", Some("start")) if held.body["Cmd"][0] == "broken" => {
                return (400, Some(serde_json::json!({"message": "exec failed"})));
            }
            ("POST", Some("start")) => held.status = "running",
            ("POST", Some("stop")) => held.status = "exited",
            ("POST", Some("rename")) => held.name = name.into(),
            ("PUT", Some("archive")) => return (200, None),
            ("POST", Some("wait")) => {
                let refuses = held.body["Entrypoint"][0] == "/bin/refuses";
                return (
                    200,
                    Some(serde_json::json!({"StatusCode": i32::from(refuses)})),
                );
            }
            ("DELETE", None) => {
                self.0.remove(at);
            }
            other => panic!("unexpected request {other:?} {target}"),
        }
        (204, None)
    }
}

/// Serves `daemon` on a socket in `dir`, one connection after another.
fn serve(dir: &std::path::Path, daemon: std::sync::Arc<std::sync::Mutex<Daemon>>) -> Client {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};
    let socket = dir.join("docker.sock");
    let server = tokio::net::UnixListener::bind(&socket).expect("listen");
    tokio::spawn(async move {
        while let Ok((stream, _)) = server.accept().await {
            let daemon = std::sync::Arc::clone(&daemon);
            tokio::spawn(async move {
                let mut stream = tokio::io::BufReader::new(stream);
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.expect("request") == 0 {
                        return;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().expect("length");
                    }
                    if head.is_empty() {
                        head = line;
                    } else if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.expect("body");
                let mut words = head.split(' ');
                let (method, target) =
                    (words.next().expect("method"), words.next().expect("target"));
                let (status, answer) = daemon.lock().expect("daemon").answer(method, target, &body);
                let answer = answer.map_or_else(String::new, |json| json.to_string());
                let length = if status == 204 {
                    String::new()
                } else {
                    format!(
                        "Content-Type: application/json\r\nContent-Length: {}\r\n",
                        answer.len()
                    )
                };
                stream
                    .write_all(
                        format!("HTTP/1.1 {status} X\r\n{length}Connection: close\r\n\r\n{answer}")
                            .as_bytes(),
                    )
                    .await
                    .expect("respond");
            });
        }
    });
    Client::new(
        socket.to_str().expect("socket path"),
        Duration::from_secs(5),
    )
    .expect("client")
}

/// The daemon does not answer the first inspection.
#[tokio::test]
async fn a_container_that_cannot_be_inspected_is_unchanged() {
    let dir = tempfile::tempdir().expect("socket directory");
    let socket = dir.path().join("absent.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
    let path = socket.to_str().expect("socket path");
    let client = Client::new(path, Duration::from_millis(50)).expect("client");
    let owner = BTreeMap::new();
    let failed = reconcile::converge(
        &client,
        "web",
        Spec::default(),
        reconcile::State::Running,
        &owner,
    );
    let error = failed.await.expect_err("nobody answers");
    assert_eq!(error.previous, Previous::Unchanged);
}

/// The check sees the files of the spec and nothing else of it, and leaves no container, whatever its answer.
#[tokio::test]
async fn a_check_runs_offline_beside_the_container_and_is_gone_after_it() {
    let dir = tempfile::tempdir().expect("socket directory");
    let daemon = std::sync::Arc::new(std::sync::Mutex::new(Daemon::default()));
    let client = serve(dir.path(), std::sync::Arc::clone(&daemon));
    let spec = Spec {
        image: "app@sha256:1".into(),
        command: Some(vec!["--serve".into()]),
        files: BTreeMap::from([("/etc/app.yml".into(), "a: 1\n".into())]),
        host_network: true,
        mounts: vec![Mount {
            kind: MountKind::Volume,
            source: "data".into(),
            target: "/data".into(),
            read_only: false,
        }],
        ..Spec::default()
    };
    client.create("app", spec.clone()).await.expect("app");
    let before = daemon.lock().expect("daemon").0.clone();
    for (program, code) in [
        ("/bin/accepts", None),
        ("/bin/refuses", Some("docker.check_failed")),
    ] {
        let command = [program.to_owned(), "check".to_owned()];
        let result = client.check("app.check-1", &spec, &command).await;
        assert_eq!(result.err().map(|failure| failure.code), code);
        assert_eq!(daemon.lock().expect("daemon").0, before);
    }
    let offline = create_body(Spec {
        offline: true,
        ..Spec::default()
    });
    let host = offline.expect("body").host_config.expect("host config");
    assert_eq!(host.network_mode.as_deref(), Some("none"));
}

#[tokio::test]
async fn a_command_survives_a_restart_and_a_replacement_that_does_not_start() {
    let dir = tempfile::tempdir().expect("socket directory");
    let daemon = std::sync::Arc::new(std::sync::Mutex::new(Daemon::default()));
    let client = serve(dir.path(), std::sync::Arc::clone(&daemon));
    let held = || daemon.lock().expect("daemon").0.clone();
    let owner = BTreeMap::from([("owner".to_owned(), "7".to_owned())]);
    let converge = async |command: &[&str], hash: &str| {
        let mut labels = owner.clone();
        labels.insert("spec".into(), hash.into());
        let spec = Spec {
            image: "example".into(),
            labels,
            command: Some(command.iter().map(|arg| (*arg).to_owned()).collect()),
            ..Default::default()
        };
        reconcile::converge(&client, "web", spec, reconcile::State::Running, &owner).await
    };

    let (changes, parked) = converge(&["serve", "--port", "80"], "one")
        .await
        .expect("create");
    assert_eq!((changes, parked.is_none()), (1, true));
    let first = held();
    assert_eq!(first.len(), 1);
    assert_eq!(
        first[0].body["Cmd"],
        serde_json::json!(["serve", "--port", "80"])
    );

    // The same spec changes nothing, and a stop and start keep the container.
    let (changes, _) = converge(&["serve", "--port", "80"], "one")
        .await
        .expect("repeat");
    assert_eq!(changes, 0);
    client.stop("web").await.expect("stop");
    client.start("web").await.expect("start");
    assert_eq!(held(), first);

    // A replacement that does not start goes, and the parked container is back with its command.
    let error = converge(&["broken"], "two")
        .await
        .expect_err("the replacement fails");
    assert_eq!(error.previous, Previous::Restored);
    assert_eq!(held(), first);

    // One that starts keeps the previous container until the caller decides.
    let (_, parked) = converge(&["other"], "three").await.expect("replace");
    assert_eq!(held().len(), 2);
    parked
        .expect("the previous container")
        .restore(&client)
        .await
        .expect("restore");
    assert_eq!(held(), first);
}
