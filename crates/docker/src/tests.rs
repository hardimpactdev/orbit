use super::*;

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
