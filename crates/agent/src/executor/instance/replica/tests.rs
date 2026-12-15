use super::*;
use uuid::Uuid;

#[test]
fn direct_destination_pull_needs_no_lan_setting_and_refuses_tunnels_or_routing() {
    let source = "192.168.42.1".parse().unwrap();
    let route = json!({"dev":"eth0","prefsrc":"192.168.42.2","dst":"192.168.42.1"});
    let link = json!({"ifname":"eth0","link_type":"ether"});
    let ip = direct(&route, &link, source, None).unwrap();
    assert_eq!(ip.to_string(), "192.168.42.2");
    assert!(direct(&route, &link, source, Some(ip)).is_ok());
    assert!(direct(&route, &link, source, Some("192.168.42.3".parse().unwrap())).is_err());
    let mut via = route.clone();
    via["gateway"] = json!("192.168.42.254");
    assert!(direct(&via, &link, source, None).is_err());
    for kind in ["wireguard", "vxlan", "tun"] {
        let mut tunnel = link.clone();
        tunnel["linkinfo"] = json!({"info_kind":kind});
        assert!(direct(&route, &tunnel, source, None).is_err());
    }
}

fn plan() -> Plan {
    Plan {
        instance_id: 1,
        generation: Uuid::new_v4(),
        snapshot: "seed-abc1234".into(),
        source: "one".into(),
        destination: "two".into(),
        source_ip: "192.168.42.1".parse().unwrap(),
        destination_ip: Some("192.168.42.2".parse().unwrap()),
        port: 8444,
        nested: Some(
            serde_json::from_value(json!({"api":"http://10.42.1.1:8080","nodes":["app-dev"]}))
                .unwrap(),
        ),
    }
}

#[test]
fn retaken_or_missing_half_does_not_match() {
    let meta = json!({"name":"seed-abcdef0","config":{},"created_at":"2026-12-10T00:00:00Z"});
    let hash = digest(&meta, "seed-abcdef0").unwrap();
    let mut retake = meta.clone();
    retake["created_at"] = json!("2026-12-11T00:00:00Z");
    assert_ne!(hash, digest(&retake, "seed-abcdef0").unwrap());
    assert!(digest(&meta, "seed-abc1234").is_err());
    assert!(
        !Identity {
            container: hash,
            inner: None
        }
        .complete(true)
    );
}

// Run only in a disposable nested environment. No existing project, listener or guest is modified.
#[test]
#[ignore = "needs isolated Incus with the inner btrfs pool"]
fn replica_stopped_pair_in_isolated_project() {
    let ctx = crate::executor::tests::ctx();
    let p = plan();
    let project = format!("proof-{}", p.generation.simple());
    let store = Store {
        local: Local::default(),
        project: project.clone(),
        pool: "inner".into(),
    };
    let local = &store.local;
    let post = |path: &str, body: Value| {
        local
            .change("POST", path, Some(&body), None, deadline(60))
            .unwrap()
    };
    post(
        "/1.0/projects",
        json!({"name":project,"config":{"features.storage.volumes":"true","features.profiles":"true"}}),
    );
    let target = plan();
    let proof = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        post(
            &format!("/1.0/storage-pools/inner/volumes/custom?project={project}"),
            json!({
            "name":"inner-1","type":"custom","config":{"security.shifted":"true"}}),
        );
        post(
            &format!("/1.0/instances?project={project}"),
            json!({
            "type":"container","name":"instance-1","profiles":["default"],"source":{"type":"none"},
            "devices":{"root":{"type":"disk","path":"/","pool":"inner"},
                "orbit-github":{"type":"disk","source":format!("/nonexistent/{project}"),
                    "path":"/opt/orbit-github-credentials","required":"false","readonly":"true"},
                "inner-pool":{"type":"disk","pool":"inner","path":nested_fleet::MOUNT,"source":"inner-1"}}}),
        );
        let manifest = json!({"commit":"abc1234","instance_id":1,"workspace_clean":true,"taken_at":"2026-12-10T00:00:00Z"});
        let path = "/home/agent/.conn/instance-1/key";
        for (file, data) in [
            ("/etc/orbit/seed-manifest.json", manifest.to_string()),
            (path, "fixture".into()),
            (
                "/etc/orbit/fanout-inner-proxy.nft",
                "dnat to 10.23.1.1:3128".into(),
            ),
            ("/etc/machine-id", "source".into()),
            ("/srv/workspace/tracked", "file".into()),
        ] {
            incus::push_file(&project, "instance-1", file, 0, 0, "0600", data.as_bytes()).unwrap();
        }
        super::super::snapshot(&project, "instance-1", &p.snapshot, State::Present).unwrap();
        assert!(store.source(&p).is_err());
        local
            .volume_snapshot_create(&project, "inner", "inner-1", &p.snapshot, deadline(60))
            .unwrap();
        let before = store.source(&p).unwrap();
        assert!(before.complete(true));
        let name = replica::container(p.generation);
        store.stage(&ctx, &p, &name).unwrap();
        let staged = store.read(Part::Container, &name, &p.snapshot).unwrap();
        store.isolated(&staged).unwrap();
        assert!(incus::pull_file(&project, &name, path).unwrap().is_none());
        assert!(
            incus::pull_file(&project, "instance-1", path)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            incus::pull_file(&project, &name, "/srv/workspace/tracked")
                .unwrap()
                .unwrap()
                .0,
            b"file"
        );
        assert_eq!(before, store.source(&p).unwrap());
        migrate(&store, &name, Part::Container, &target);
        migrate(&store, "inner-1", Part::Inner, &target);
        let received = replica::container(target.generation);
        store.owned(&received, &target).unwrap();
        store
            .volume_owned(&target, &replica::volume(target.generation))
            .unwrap();
        assert_eq!(
            incus::pull_file(&project, &received, "/srv/workspace/tracked")
                .unwrap()
                .unwrap()
                .0,
            b"file"
        );
        assert!(
            incus::pull_file(&project, &received, path)
                .unwrap()
                .is_none()
        );
        let verified = store
            .verify(&ctx, &target, "10.24.2.1".parse().unwrap())
            .unwrap();
        assert!(verified.identity.complete(true));
        let inner = super::super::nested::Inner {
            project: project.clone(),
            pool: "inner".into(),
            id: 2,
        };
        inner
            .copy_snapshot(&verified.volume(), &target.snapshot)
            .unwrap();
        let mut order = super::super::copy_order(
            &ctx.roles,
            &project,
            2,
            "instance-2",
            &super::super::CopyFrom {
                project: &project,
                instance: &received,
                snapshot: &target.snapshot,
            },
            Some("inner"),
        );
        // The isolated project has no application network or ACL.
        order.devices.as_mut().unwrap().remove("eth0");
        orbit_incus::instance_ensure(&order).unwrap();
        prepare_feature(&project, "instance-2", "orbit", true).unwrap();
        let file = |path: &str| {
            incus::pull_file(&project, "instance-2", path)
                .unwrap()
                .map(|(bytes, _)| bytes)
        };
        assert!(file("/etc/machine-id").is_none());
        assert!(file("/etc/orbit/seed-manifest.json").is_none());
        assert_eq!(
            file("/etc/orbit/fanout-inner-proxy.nft").unwrap(),
            b"dnat to 10.24.2.1:3128"
        );
        incus::push_file(
            &project,
            "instance-2",
            "/srv/workspace/tracked",
            0,
            0,
            "0600",
            b"own",
        )
        .unwrap();
        assert_eq!(
            incus::pull_file(&project, &received, "/srv/workspace/tracked")
                .unwrap()
                .unwrap()
                .0,
            b"file"
        );
        store.cleanup(&target, false).unwrap();
        assert_eq!(file("/srv/workspace/tracked").unwrap(), b"own");
        store.cleanup(&p, true).unwrap();
    }));
    for name in [
        "instance-2".into(),
        replica::container(target.generation),
        replica::container(p.generation),
        "instance-1".into(),
    ] {
        local
            .delete_instance(&project, &name, deadline(60))
            .unwrap();
    }
    for name in [
        "inner-2".to_owned(),
        replica::volume(target.generation),
        "inner-1".to_owned(),
    ] {
        orbit_incus::volume_ensure(&VolumeRequest {
            project: project.clone(),
            pool: "inner".into(),
            name,
            state: State::Absent,
            timeout_ms: 60_000,
            with_snapshots: true,
            ..Default::default()
        })
        .unwrap();
    }
    local
        .change::<Value>(
            "DELETE",
            &format!("/1.0/projects/{project}"),
            None,
            None,
            deadline(60),
        )
        .unwrap();
    if let Err(e) = proof {
        std::panic::resume_unwind(e);
    }
}

#[test]
fn proxy_rebind_changes_only_the_outer_address() {
    let old = "10.23.1.1".parse().unwrap();
    let new = "10.24.2.1".parse().unwrap();
    assert_eq!(
        replace_address("ip daddr 10.23.1.10 dnat to 10.23.1.1:3128", old, new),
        "ip daddr 10.23.1.10 dnat to 10.24.2.1:3128"
    );
}

// Incus on a fan-out clone only has its local socket. Terminate TLS on loopback for the
// two disposable operation websockets only, without configuring an Incus network listener.
fn migrate(store: &Store, src: &str, part: Part, target: &Plan) {
    use std::{net::TcpListener as Listener, sync::Arc};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, UnixStream},
    };
    let (operation, secrets) = store
        .local
        .migration_offer(
            &store.path(part, src, &target.snapshot),
            &json!({"name":target.snapshot,"migration":true,"live":false,"volume_only":true}),
            deadline(30),
        )
        .unwrap();
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    #[expect(deprecated, reason = "Use the same ring provider as the agent")]
    let provider = rustls::crypto::ring::default_provider();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
        )
        .unwrap();
    let listener = Listener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut plan = target.clone();
    plan.source_ip = Ipv4Addr::LOCALHOST;
    plan.port = listener.local_addr().unwrap().port();
    let urls: Vec<_> = secrets
        .values()
        .map(|secret| format!("GET {operation}/websocket?secret={secret} HTTP/1.1"))
        .collect();
    let ticket = Ticket {
        plan: plan.clone(),
        operation: operation.clone(),
        part,
        certificate: cert.cert.pem(),
        secrets,
        architecture: std::env::consts::ARCH.into(),
        bridge: "10.23.1.1".parse().unwrap(),
    };
    assert!(ticket.source(target, part, &operation).is_err());
    let other = match part {
        Part::Container => Part::Inner,
        Part::Inner => Part::Container,
    };
    assert!(ticket.source(&plan, other, &operation).is_err());
    let (path, body) = store
        .pull_request(&plan, part, &ticket, &operation)
        .unwrap();
    let (done, stop) = tokio::sync::oneshot::channel::<()>();
    let relay = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let serve = async move {
            let tls = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
            let listener = TcpListener::from_std(listener).unwrap();
            let mut work = tokio::task::JoinSet::new();
            for _ in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut stream = tls.accept(tcp).await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") && header.len() < 4096 {
                    header.push(stream.read_u8().await.unwrap());
                }
                let text = std::str::from_utf8(&header).unwrap();
                let request = text.lines().next().unwrap();
                assert!(urls.iter().any(|url| url == request));
                let key = text
                    .lines()
                    .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
                    .unwrap();
                assert!(
                    key.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c))
                );
                let mut local = UnixStream::connect(orbit_incus::DEFAULT_SOCKET)
                    .await
                    .unwrap();
                let upgrade = format!(
                    "{request}\r\nHost: unix.socket\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                     Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n"
                );
                local.write_all(upgrade.as_bytes()).await.unwrap();
                work.spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut local).await;
                });
            }
            // Incus may keep a websocket open beyond the terminal operation receipt.
            let _ = stop.await;
            work.shutdown().await;
        };
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(50), serve)
                .await
                .unwrap()
        });
    });
    let outcome = store
        .local
        .change("POST", &path, Some(&body), None, deadline(35));
    if let Err(e) = outcome {
        panic!("Incus {part:?} pull failed: {}", e.code);
    }
    store
        .local
        .finish_migration(&operation, deadline(10))
        .unwrap();
    let _ = done.send(());
    relay.join().unwrap();
}
