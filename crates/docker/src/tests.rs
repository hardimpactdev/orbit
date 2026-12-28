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
