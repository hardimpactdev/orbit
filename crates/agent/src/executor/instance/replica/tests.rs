use super::*;
use orbit_proto::create_failure::confirmed_cause;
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

pub(super) fn plan() -> Plan {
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
fn nested_replica_capacity_and_writable_copies_follow_applied_node_settings() {
    use super::super::{CopyFrom, GIB, copy_order};
    let temp = tempfile::tempdir().unwrap();
    let mut settings = crate::executor::roles::tests::settings("orbit");
    settings.state = temp.path().display().to_string();
    let apply = |cap| {
        crate::executor::role::resolve_settings(
            &settings,
            Some(orbit_proto::RoleSettings {
                nested_fleet: Some(true),
                nested_memory_cap_gib: cap,
                ..Default::default()
            }),
        )
        .unwrap();
    };
    let mut fleet = plan().nested.unwrap();
    fleet.memory = Some("32GiB".into());
    let host = Some(3024 * GIB / 100);
    // A 40 GiB root beside the default 60 GiB inner volume.
    let pool = 100 * GIB;
    let admit = |ram, free| check_capacity(&settings, Some(&fleet), ram, free);
    apply(None);
    let too_small = admit(host, pool).unwrap_err();
    assert_eq!(too_small.code(), "instance.replica_capacity");
    // Known memory below the limit proves the node cannot hold the copy.
    let too_small = too_small.in_phase("container");
    assert_eq!(confirmed_cause(&too_small), Some(too_small.code()));
    admit(Some(64 * GIB), pool).unwrap();
    assert_eq!(
        FeatureMemory::resolve(&settings, &fleet).unwrap().limit,
        "32GiB"
    );

    apply(Some(10));
    admit(host, pool).unwrap();
    for (ram, free, confirmed) in [
        (None, pool, false),
        (Some(10 * GIB), pool, true),
        (host, pool - 1, false),
    ] {
        let error = admit(ram, free).unwrap_err().in_phase("container");
        assert_eq!(error.code(), "instance.replica_capacity");
        assert_eq!(confirmed_cause(&error).is_some(), confirmed, "{ram:?}");
    }
    let mut invalid = fleet.clone();
    invalid.memory = Some("plenty".into());
    let error = check_capacity(&settings, Some(&invalid), host, pool).unwrap_err();
    assert_eq!(confirmed_cause(&error), None, "{error}");
    let seed = CopyFrom {
        project: "orbit-nested",
        instance: "replica",
        snapshot: "seed-abc1234",
    };
    for id in [2, 3] {
        let memory = FeatureMemory::resolve(&settings, &fleet).unwrap();
        let order = copy_order(
            &settings,
            seed.project,
            id,
            &format!("instance-{id}"),
            &seed,
            Some(("pool", memory.limit)),
        );
        let mut config = json!(order.config.unwrap());
        assert_eq!(config["limits.memory"], "10GiB");
        prepare_feature_config(
            config.as_object_mut().unwrap(),
            true,
            super::super::release_settings_for_host(host, Some(4)),
        );
        assert_eq!(config["limits.memory"], "10GiB");
    }
    assert_eq!(fleet.memory(), "32GiB");
    apply(None);
    assert_eq!(
        admit(host, pool).unwrap_err().code(),
        "instance.replica_capacity"
    );
    check_capacity(&settings, None, None, 40 * GIB).unwrap();
    assert!(check_capacity(&settings, None, None, 40 * GIB - 1).is_err());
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

fn test_ticket(plan: &Plan, part: Part) -> Ticket {
    Ticket {
        inner_transfer: None,
        plan: plan.clone(),
        part,
        operation: format!("/1.0/operations/{}", Uuid::new_v4()),
        certificate: rcgen::generate_simple_self_signed(vec![plan.source_ip.to_string()])
            .unwrap()
            .cert
            .pem(),
        port: plan.port,
        secrets: BTreeMap::from([
            ("control".into(), "fixture-control".into()),
            ("fs".into(), "fixture-fs".into()),
        ]),
        architecture: std::env::consts::ARCH.into(),
        bridge: "10.23.1.1".parse().unwrap(),
    }
}

#[test]
fn restricted_receivers_use_push_without_disclosing_the_offer() {
    let plan = plan();
    for part in [Part::Container, Part::Inner] {
        let mut ticket = test_ticket(&plan, part);
        assert_eq!(
            ticket.source(&plan, part, &ticket.operation).unwrap(),
            json!({"type":"migration","mode":"push","refresh":false,
                "live":false,"instance_only":true,"volume_only":true})
        );
        assert!(ticket.source(&plan, part, "/1.0/operations/other").is_err());
        for value in ["fixture-control", "bad&extra=x", ""] {
            ticket.secrets.insert("fs".into(), value.into());
            assert!(ticket.source(&plan, part, &ticket.operation).is_err());
        }
        ticket.secrets.remove("fs");
        assert!(ticket.source(&plan, part, &ticket.operation).is_err());
    }
}

#[test]
fn a_different_certificate_for_the_same_address_is_rejected() {
    let mut plan = plan();
    plan.source_ip = Ipv4Addr::LOCALHOST;
    let listener = std::net::TcpListener::bind((plan.source_ip, 0)).unwrap();
    plan.port = listener.local_addr().unwrap().port();
    let ticket = test_ticket(&plan, Part::Container);
    relay::open(
        listener,
        plan.source_ip,
        (plan.generation, Part::Container),
        &ticket.operation,
        &ticket.secrets,
        None,
        &crate::executor::bus::Running::default(),
    )
    .unwrap();
    let error =
        relay::bridge(&ticket, &ticket.operation, &ticket.secrets, deadline(10)).unwrap_err();
    relay::close(&crate::executor::tests::ctx().roles, plan.generation, None).unwrap();
    assert_eq!(error.code(), "incus.api_failed");
    assert!(error.message().contains("TLS handshake failed"));
    assert!(!error.message().contains("fixture"));
}

// Exercise Incus's volume file API on the disposable project without starting a guest.
fn inner_file(project: &str, volume: &str, write: Option<&'static str>) -> Vec<u8> {
    volume_file("inner", project, volume, write)
}

fn volume_file(pool: &str, project: &str, volume: &str, write: Option<&'static str>) -> Vec<u8> {
    let url = format!(
        "http://incus/1.0/storage-pools/{pool}/volumes/custom/{volume}/files?project={project}&path=/marker"
    );
    let limit = Duration::from_secs(10);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let client = orbit_http::hardened_client(limit, limit)
                .unix_socket(orbit_incus::DEFAULT_SOCKET)
                .build()
                .unwrap();
            if let Some(data) = write {
                client
                    .post(&url)
                    .body(data)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap();
            }
            let response = client
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            orbit_http::read_bounded_bytes(response, 1024)
                .await
                .unwrap()
        })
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
        socket: None,
        project: project.clone(),
        pool: "inner".into(),
    };
    let local = &store.local;
    let post = |path: &str, body: Value| {
        local
            .change("POST", path, Some(&body), None, deadline(60))
            .unwrap()
    };
    let mut host = instances::install(&ctx.roles, FLAVOR)
        .into_iter()
        .find_map(|step| match step {
            crate::executor::roles::Step::InstanceHost(host) => Some(host),
            _ => None,
        })
        .unwrap();
    host.bridge = "incusbr0".into();
    let config = instances::nested_project_config(&host);
    assert_eq!(config["restricted"], "true");
    assert_eq!(config["restricted.containers.privilege"], "isolated");
    post("/1.0/projects", json!({"name":project,"config":config}));
    let target = plan();
    let proof = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        post(
            &format!("/1.0/storage-pools/inner/volumes/custom?project={project}"),
            json!({
            "name":"inner-1","type":"custom","config":{"security.shifted":"true"}}),
        );
        assert_eq!(inner_file(&project, "inner-1", Some("paired")), b"paired");
        post(
            &format!("/1.0/instances?project={project}"),
            json!({
            "type":"container","name":"instance-1","profiles":["default"],"source":{"type":"none"},
            "config":{"security.idmap.isolated":"true","security.nesting":"true"},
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
        let name = store.stage_root(&p, &before, None).unwrap();
        store.scrub_stage(&ctx, &p, &name).unwrap();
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
        // Simulate deployment removing the old seed between the two transfers.
        // No source lock remains held and the independently staged pair still transfers.
        {
            let _deploy = instance_lock::hold(p.instance_id);
            local
                .volume_snapshot_delete(&project, "inner", "inner-1", &p.snapshot, deadline(60))
                .unwrap();
            assert!(store.source(&p).is_err());
        }
        migrate(&store, &replica::volume(p.generation), Part::Inner, &target);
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
        assert_eq!(inner_file(&project, "inner-2", None), b"paired");
        assert_eq!(inner_file(&project, "inner-2", Some("own")), b"own");
        assert_eq!(inner_file(&project, &verified.volume(), None), b"paired");
        assert_eq!(inner_file(&project, "inner-1", None), b"paired");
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
            Some(("inner", "10GiB".into())),
        );
        // The isolated project has no application network or ACL.
        order.devices.as_mut().unwrap().remove("eth0");
        orbit_incus::instance_ensure(&order).unwrap();
        let config = |name: &str| {
            let instance: Value = local
                .query(
                    &format!("/1.0/instances/{name}?project={project}"),
                    deadline(30),
                )
                .unwrap();
            instance["expanded_config"].clone()
        };
        assert_eq!(config(&received)["boot.autostart"], "false");
        assert_eq!(config("instance-2")["boot.autostart"], "false");
        prepare_feature(&project, "instance-2", "orbit", Some(("inner", 2))).unwrap();
        let effective = config("instance-2");
        assert_eq!(effective["limits.memory"], "10GiB");
        for key in ["boot.autostart", MARK, BRIDGE] {
            assert!(effective.get(key).is_none(), "{key}");
        }
        assert_eq!(config(&received)[MARK], target.generation.to_string());
        assert_eq!(config(&received)["boot.autostart"], "false");
        let writable: Value = local
            .query(
                &format!("/1.0/storage-pools/inner/volumes/custom/inner-2?project={project}"),
                deadline(30),
            )
            .unwrap();
        assert!(writable["config"].get(MARK).is_none());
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
        let mut foreign = verified.identity.clone();
        foreign.inner = Some("0".repeat(64));
        assert!(store.cleanup(&target, Some(&foreign)).is_err());
        store.owned(&received, &target).unwrap();
        // An interrupted retirement deleted only the container.
        local
            .delete_instance(&project, &received, deadline(60))
            .unwrap();
        store.cleanup(&target, Some(&verified.identity)).unwrap();
        store.cleanup(&target, Some(&verified.identity)).unwrap();
        assert_eq!(file("/srv/workspace/tracked").unwrap(), b"own");
        store.cleanup(&p, None).unwrap();
        assert_eq!(inner_file(&project, "inner-2", None), b"own");
        let policy: Value = local
            .query(&format!("/1.0/projects/{project}"), deadline(30))
            .unwrap();
        assert_eq!(policy["config"]["restricted"], "true");
        assert!(incus::exists(&project, "instance-1").unwrap());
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
        replica::volume(p.generation),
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
    let (operation, secrets) = store
        .local
        .migration_offer(
            &store.path(part, src, &target.snapshot),
            &json!({"name":target.snapshot,"migration":true,"live":false,"volume_only":true}),
            deadline(30),
        )
        .unwrap();
    let mut plan = target.clone();
    plan.source_ip = Ipv4Addr::LOCALHOST;
    let listener = std::net::TcpListener::bind((plan.source_ip, 0)).unwrap();
    let (certificate, port) = relay::open(
        listener,
        plan.source_ip,
        (plan.generation, Part::Container),
        &operation,
        &secrets,
        None,
        &crate::executor::bus::Running::default(),
    )
    .unwrap();
    plan.port = port;
    let ticket = Ticket {
        inner_transfer: None,
        plan: plan.clone(),
        operation: operation.clone(),
        part,
        certificate,
        port,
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
        .pull_request(&plan, part, &ticket, &operation, &store.driver().unwrap())
        .unwrap();
    store.receive(&ticket, &path, &body, deadline(35)).unwrap();
    store
        .local
        .finish_migration(&operation, deadline(10))
        .unwrap();
    relay::close(
        &crate::executor::tests::ctx().roles,
        plan.generation,
        Some((Part::Container, &operation)),
    )
    .unwrap();
}

#[test]
fn cleanup_fences_late_orders_without_interrupting_a_running_pull() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = crate::executor::tests::ctx();
    ctx.journal_dir = dir.path().to_owned();
    let p = plan();
    let active = claim(&ctx, &p, false).unwrap();
    assert!(claim(&ctx, &p, true).is_err());
    drop(active);
    let cleanup = claim(&ctx, &p, true).unwrap();
    assert_eq!(
        claim(&ctx, &p, true).err().unwrap().code(),
        "instance.replica_busy"
    );
    assert!(claim(&ctx, &plan(), true).is_ok());
    drop(cleanup);
    // Reopen the persisted fence as a fresh executor would.
    drop(claim(&ctx, &p, true).unwrap());
    assert!(claim(&ctx, &p, false).is_err());
    assert!(claim(&ctx, &plan(), false).is_ok());
}

/// Whether `ip:port` can be bound again within a second. A process another test forks holds a copy of a closed relay's
/// listener until it runs its own program, so the port can stay bound for a few milliseconds after the relay stops.
fn freed(ip: Ipv4Addr, port: u16) -> bool {
    (0..100).any(|_| {
        std::net::TcpListener::bind((ip, port)).is_ok() || {
            std::thread::sleep(std::time::Duration::from_millis(10));
            false
        }
    })
}

#[test]
fn two_relays_are_independent_and_interruption_leaves_existing_listener_alone() {
    let roles = crate::executor::tests::ctx().roles;
    let ip = Ipv4Addr::LOCALHOST;
    let existing = std::net::TcpListener::bind((ip, 0)).unwrap();
    let first = existing.local_addr().unwrap().port();
    let operation = format!("/1.0/operations/{}", Uuid::new_v4());
    let secrets = test_ticket(&plan(), Part::Container).secrets;
    let running = crate::executor::bus::Running::default();
    let open = |id| {
        let listener = relay::bind(ip, first, &[]).unwrap();
        relay::open(
            listener,
            ip,
            (id, Part::Container),
            &operation,
            &secrets,
            None,
            &running,
        )
        .unwrap()
        .1
    };
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let one = open(a);
    let two = open(b);
    assert_ne!(one, two);
    assert!(relay::close(&roles, a, Some((Part::Container, "another part"))).is_err());
    assert!(std::net::TcpListener::bind((ip, one)).is_err());
    relay::close(&roles, a, None).unwrap();
    relay::close(&roles, a, None).unwrap();
    assert!(freed(ip, one), "port {one} stayed bound");
    assert!(std::net::TcpListener::bind((ip, two)).is_err());
    relay::close(&roles, b, None).unwrap();
    assert!(freed(ip, two), "port {two} stayed bound");
    assert!(std::net::TcpListener::bind((ip, first)).is_err());
}

/// The relay thread's guard releases the swap protection and only its own session, even when the
/// thread panics. A guard on another thread leaves a session it does not own alone.
#[test]
fn a_relay_thread_releases_protection_on_panic_and_never_removes_another_session() {
    let roles = crate::executor::tests::ctx().roles;
    let running = crate::executor::bus::Running::default();
    let hold = running.hold_relay().unwrap();
    assert_eq!(running.relays_now(), 1);
    let id = Uuid::new_v4();
    let panicked = std::thread::spawn(move || {
        let _live = relay::Live::new((id, Part::Container), hold);
        panic!("relay failed");
    })
    .join();
    assert!(panicked.is_err());
    assert_eq!(
        running.relays_now(),
        0,
        "a panicking relay kept the swap protection"
    );

    // A stale guard for the same generation leaves the live session of another thread alone.
    let ip = Ipv4Addr::LOCALHOST;
    let listener = std::net::TcpListener::bind((ip, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let operation = format!("/1.0/operations/{}", Uuid::new_v4());
    let secrets = test_ticket(&plan(), Part::Container).secrets;
    relay::open(
        listener,
        ip,
        (id, Part::Container),
        &operation,
        &secrets,
        None,
        &running,
    )
    .unwrap();
    assert_eq!(running.relays_now(), 1);
    drop(relay::Live::new(
        (id, Part::Container),
        running.hold_relay().unwrap(),
    ));
    assert_eq!(
        running.relays_now(),
        1,
        "a stale guard released a live relay"
    );
    assert!(std::net::TcpListener::bind((ip, port)).is_err());
    relay::close(&roles, id, None).unwrap();
    assert_eq!(
        running.relays_now(),
        0,
        "a stopped relay kept the swap protection"
    );
    assert!(freed(ip, port), "port {port} stayed bound");
}

#[test]
fn sealed_ticket_and_pull_must_agree_on_the_inner_protocol() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = crate::executor::tests::ctx();
    ctx.roles.state = dir.path().display().to_string();
    let key = crate::credentials::seal_key(&dir.path().join("seal.key")).unwrap();
    let mut ticket = test_ticket(&plan(), Part::Inner);
    let mode = Some(InnerTransfer::ZfsRefresh);
    ticket.inner_transfer = mode;
    let mut offer = Offer {
        zfs_lock: None,
        stage_inner: false,
        shared_stage: false,
        inner_transfer: mode,
        operation: ticket.operation.clone(),
        sealed: seal::seal(&key.public(), &serde_json::to_vec(&ticket).unwrap()).unwrap(),
    };
    assert!(Ticket::open_refresh(&ctx, &offer).is_ok());
    assert!(
        ticket
            .source(&ticket.plan, Part::Inner, &offer.operation)
            .is_err()
    );
    offer.inner_transfer = None;
    assert!(Ticket::open_refresh(&ctx, &offer).is_err());
    ticket.inner_transfer = None;
    offer.inner_transfer = mode;
    offer.sealed = seal::seal(&key.public(), &serde_json::to_vec(&ticket).unwrap()).unwrap();
    assert!(Ticket::open_refresh(&ctx, &offer).is_err());
}

pub(super) fn stage_store(fake: &orbit_incus::fake::Fake) -> Store {
    fake.insert(
        "/1.0/storage-pools/pool",
        json!({"name":"pool","driver":"zfs","config":{}}),
    );
    Store {
        local: Local::at(&fake.socket()),
        socket: Some(fake.socket()),
        pool: "pool".into(),
        project: "nested".into(),
    }
}

// Staged imports in the fake can omit the container status and snapshot lists.
pub(super) fn staged_instance(
    store: &Store,
    name: &str,
) -> Result<Option<incus::Present>, ActionError> {
    let path = format!("/1.0/instances/{name}?project={}", store.project);
    let meta = store
        .local
        .query_optional::<Value>(&path, deadline(5))
        .map_err(incus_error)?;
    Ok(meta.map(|c| incus::Present {
        status: c["status"].as_str().unwrap_or("Stopped").into(),
        config: serde_json::from_value(c["config"].clone()).unwrap(),
        snapshots: vec![],
    }))
}

pub(super) fn source_pair(fake: &orbit_incus::fake::Fake, p: &Plan) -> (Store, Identity) {
    let store = stage_store(fake);
    fake.insert(
        "/1.0/storage-pools/pool",
        json!({"name":"pool","driver":"btrfs","config":{}}),
    );
    let seed = json!({"name":p.snapshot, "created_at":"2026-01-01T00:00:00Z", "config":{}});
    fake.insert(
        &store.path(Part::Inner, "inner-1", &p.snapshot),
        seed.clone(),
    );
    let mut root = seed;
    root["stateful"] = json!(false);
    root["devices"] = json!({(nested_fleet::DEVICE):{"pool":"pool","path":nested_fleet::MOUNT,"source":"inner-1"}});
    fake.insert(
        &store.path(Part::Container, "instance-1", &p.snapshot),
        root,
    );
    let before = store.source(p).unwrap();
    (store, before)
}

#[test]
fn refresh_root_checks_the_pair_and_cleanup_removes_only_the_container() {
    let fake = orbit_incus::fake::Fake::new();
    let p = plan();
    let (store, before) = source_pair(&fake, &p);
    let mode = Some(InnerTransfer::ZfsRefresh);
    let mut stale = before.clone();
    stale.inner = Some("0".repeat(64));
    assert_eq!(
        store.stage_root(&p, &stale, mode).unwrap_err().code(),
        INVALID
    );
    let name = store.stage_root(&p, &before, mode).unwrap();
    let root = format!("/1.0/instances/{name}?project=nested");
    assert!(fake.doc(&root).is_some());
    assert!(
        fake.doc(&volume_path(&replica::volume(p.generation)))
            .is_none()
    );
    store.cleanup(&p, None).unwrap();
    store.cleanup(&p, None).unwrap();
    assert!(fake.doc(&root).is_none());
    assert!(
        fake.calls()
            .iter()
            .all(|c| c.method == "GET" || !c.target.contains("/volumes/"))
    );
}

#[test]
fn a_seed_larger_than_the_plan_is_refused_before_any_write() {
    let fake = orbit_incus::fake::Fake::new();
    let mut p = plan();
    let (store, _) = source_pair(&fake, &p);
    let seed = store.path(Part::Inner, "inner-1", &p.snapshot);
    let pool = |driver: &str| {
        fake.insert(
            "/1.0/storage-pools/pool",
            json!({"name":"pool","driver":driver,"config":{}}),
        );
    };
    let mut case = |driver: &str, size: Option<&str>, inner_size: &str| {
        pool(driver);
        let mut snapshot = fake.doc(&seed).unwrap();
        snapshot["config"] = size.map_or(json!({}), |size| json!({"size":size}));
        fake.insert(&seed, snapshot);
        p.nested.as_mut().unwrap().inner_size = Some(inner_size.into());
        p.clone()
    };
    for (driver, size, inner_size) in [
        ("zfs", Some("60GiB"), "60GiB"),
        ("zfs", Some("64424509440"), "60GiB"),
        ("zfs", Some("61440MiB"), "60GiB"),
        ("zfs", Some("30GiB"), "60GiB"),
        ("zfs", None, "30GiB"),
        ("btrfs", Some("60GiB"), "30GiB"),
    ] {
        let p = case(driver, size, inner_size);
        let identity = store.source(&p).unwrap();
        assert!(
            store.hold_source(&p, &identity).is_ok(),
            "{driver} {size:?} {inner_size}"
        );
    }

    // One byte over is refused too, at the check of the seed and at each path that would copy it.
    for (size, inner_size) in [("60GiB", "30GiB"), ("64424509441", "60GiB")] {
        // The identity of the same seed, as an inspection under a plan that fits it answered.
        let identity = store.source(&case("zfs", Some(size), "64GiB")).unwrap();
        let p = case("zfs", Some(size), inner_size);
        let refresh = Some(InnerTransfer::ZfsRefresh);
        for error in [
            store.source(&p).unwrap_err(),
            store.hold_source(&p, &identity).err().unwrap(),
            store.stage_root(&p, &identity, None).unwrap_err(),
            store.stage_root(&p, &identity, refresh).unwrap_err(),
        ] {
            assert_eq!(error.code(), "instance.replica_size");
            assert!(error.message().contains(size), "{error:?}");
            assert!(error.message().contains(inner_size), "{error:?}");
        }
    }
    assert!(fake.calls().iter().all(|c| c.method == "GET"));
}

#[test]
fn snapshot_only_root_stages_the_inner_seed_eagerly() {
    let fake = orbit_incus::fake::Fake::new();
    let p = plan();
    let (store, before) = source_pair(&fake, &p);
    store.stage_root(&p, &before, None).unwrap();
    let name = replica::volume(p.generation);
    assert!(
        fake.doc(&store.path(Part::Inner, &name, &p.snapshot))
            .is_some()
    );
    // An older Hub can still request refresh on the inner offer.
    let refresh = Some(InnerTransfer::ZfsRefresh);
    for ancestors in [None, Some(&[][..])] {
        let (volume, mode, lease) = store
            .prepare_inner(&p, &before, refresh, ancestors)
            .unwrap();
        assert_eq!((volume, mode), (name.clone(), None));
        assert!(lease.is_none());
    }
}

#[test]
fn inner_fallback_rechecks_both_halves_before_cloning_the_seed() {
    let fake = orbit_incus::fake::Fake::new();
    let p = plan();
    let (store, before) = source_pair(&fake, &p);
    let mode = InnerTransfer::ZfsRefresh;
    store.stage_root(&p, &before, Some(mode)).unwrap();
    let offer = || {
        store
            .prepare_inner(&p, &before, Some(mode), Some(&[]))
            .map(|(name, mode, lease)| (name, mode, lease.is_some()))
    };
    let name = replica::volume(p.generation);
    for (part, source) in [(Part::Container, "instance-1"), (Part::Inner, "inner-1")] {
        let path = store.path(part, source, &p.snapshot);
        let seed = fake.doc(&path).unwrap();
        let mut retake = seed.clone();
        retake["created_at"] = json!("2026-01-02T00:00:00Z");
        fake.insert(&path, retake);
        assert_eq!(offer().unwrap_err().code(), INVALID);
        assert!(fake.doc(&volume_path(&name)).is_none());
        fake.insert(&path, seed);
    }
    let path = store.path(Part::Inner, "inner-1", &p.snapshot);
    let seed = fake.doc(&path).unwrap();
    store
        .local
        .change::<Value>("DELETE", &path, None, None, deadline(5))
        .unwrap();
    assert_eq!(
        offer().unwrap_err().code(),
        "instance.default_seed_unpaired"
    );
    assert!(fake.doc(&volume_path(&name)).is_none());
    fake.insert(&path, seed);
    assert_eq!(offer().unwrap(), (name.clone(), None, false));
    let volume = fake.doc(&volume_path(&name)).unwrap();
    assert_eq!(volume["source"]["name"], format!("inner-1/{}", p.snapshot));
    assert_eq!(volume["config"][MARK], p.generation.to_string());
    assert_eq!(volume["config"]["security.shifted"], "true");
    assert!(
        fake.doc(&store.path(Part::Inner, &name, &p.snapshot))
            .is_some()
    );
}

fn volume_path(name: &str) -> String {
    format!("/1.0/storage-pools/pool/volumes/custom/{name}?project=nested")
}

pub(super) fn put_receive(fake: &orbit_incus::fake::Fake, body: &Value, snapshots: &[(&str, u8)]) {
    let mut meta = body.clone();
    meta["used_by"] = json!([]);
    let name = body["name"].as_str().unwrap();
    fake.insert(&volume_path(name), meta);
    for &(snapshot, day) in snapshots {
        fake.insert(
            &volume_path(&format!("{name}/snapshots/{snapshot}")),
            json!({"name":snapshot,"created_at":format!("2026-01-{day:02}T00:00:00Z"),"config":{}}),
        );
    }
}

#[test]
fn an_answer_carries_only_lock_stats_that_are_not_zero() {
    let lock = replica::ZfsLock {
        wait_ms: 0,
        hold_ms: 7,
    };
    let answer = json!({"generation": "g"});
    assert_eq!(
        with_zfs_lock(answer.clone(), lock)["zfs_lock"],
        json!({"wait_ms": 0, "hold_ms": 7})
    );
    assert_eq!(
        with_zfs_lock(answer.clone(), replica::ZfsLock::default()),
        answer
    );
    // A plain probe answers an address, which has no room for them.
    assert_eq!(with_zfs_lock(json!("192.0.2.1"), lock), "192.0.2.1");
}

/// Applies a refresh as Incus 7.8 does (`CompareSnapshots`, then the ZFS driver): it drops target snapshots the
/// source does not have at the same second, then sends the source's snapshots newer than the newest common one.
/// Answers what it sent and whether that was incremental.
fn incus_refresh<'a>(
    fake: &orbit_incus::fake::Fake,
    store: &Store,
    body: &Value,
    source: &[(&'a str, u8)],
) -> (Vec<&'a str>, bool) {
    let name = body["name"].as_str().unwrap();
    let time = |day: u8| format!("2026-01-{day:02}T00:00:00Z");
    let mut base = 0;
    if body["source"]["refresh"] == true {
        assert_eq!(body["source"]["refresh_exclude_older"], true);
        for held in volume_seeds(store, name) {
            let at = store.read(Part::Inner, name, &held).unwrap()["created_at"].clone();
            match source
                .iter()
                .find(|(s, day)| *s == held && at == time(*day))
            {
                Some((_, day)) => base = base.max(*day),
                None => store
                    .local
                    .volume_snapshot_delete("nested", "pool", name, &held, deadline(5))
                    .unwrap(),
            }
        }
    }
    let sent: Vec<_> = source.iter().filter(|(_, day)| *day > base).collect();
    let snapshots: Vec<_> = sent.iter().map(|(s, day)| (*s, *day)).collect();
    if base == 0 {
        put_receive(fake, body, &snapshots);
    } else {
        // An existing volume keeps its own configuration.
        let meta = fake.doc(&volume_path(name)).unwrap();
        put_receive(fake, &meta, &snapshots);
    }
    (sent.iter().map(|(s, _)| *s).collect(), base != 0)
}

fn volume_seeds(store: &Store, volume: &str) -> Vec<String> {
    let mut seeds = store
        .local
        .volume_snapshot_list("nested", "pool", volume, deadline(5))
        .unwrap();
    seeds.sort();
    seeds
}

const A: &str = "seed-aaaaaaa";
const B: &str = "seed-bbbbbbb";
const C: &str = "seed-ccccccc";
const D: &str = "seed-ddddddd";
const E: &str = "seed-eeeeeee";
const F: &str = "seed-fffffff";
const STAGE: &str = "inner-stage-src-1";
const REFRESH: Option<InnerTransfer> = Some(InnerTransfer::ZfsRefresh);

/// The default `inner-1` on a ZFS pool with these seeds, each with its container snapshot.
fn default_seeds(fake: &orbit_incus::fake::Fake, store: &Store, seeds: &[(&str, u8)]) {
    let p = plan();
    let live = Stage::new(store, &p, Side::Destination).unwrap();
    let mut body = live.receiver(false);
    body["name"] = json!("inner-1");
    if fake.doc(&volume_path("inner-1")).is_some() {
        for old in volume_seeds(store, "inner-1") {
            let path = store.path(Part::Inner, "inner-1", &old);
            store
                .local
                .change::<Value>("DELETE", &path, None, None, deadline(5))
                .unwrap();
        }
    }
    put_receive(fake, &body, seeds);
    for (name, day) in seeds {
        fake.insert(
            &store.path(Part::Container, "instance-1", name),
            json!({"name":name,"created_at":format!("2026-01-{day:02}T00:00:00Z"),"config":{},"stateful":false,
                "devices":{(nested_fleet::DEVICE):{"pool":"pool","path":nested_fleet::MOUNT,"source":"inner-1"}}}),
        );
    }
}

fn order(destination: &str, snapshot: &str) -> Plan {
    Plan {
        generation: Uuid::new_v4(),
        destination: destination.into(),
        snapshot: snapshot.into(),
        ..plan()
    }
}

/// One staging of `p` from the default's `seeds`. Answers what the local refresh copied, or None when it was skipped.
fn staged<'a>(
    fake: &orbit_incus::fake::Fake,
    store: &Store,
    p: &Plan,
    seeds: &[(&'a str, u8)],
    ancestors: &[&str],
) -> Result<Option<Vec<&'a str>>, ActionError> {
    let identity = store.source(p).unwrap().inner.unwrap();
    let ancestors: Vec<String> = ancestors.iter().map(|&s| s.into()).collect();
    let mut copied = None;
    let stage = Stage::new(store, p, Side::Source).unwrap();
    assert!(stage.source_with(&identity, &ancestors, |live, body| {
        assert_eq!(live, "inner-1");
        assert!(copied.is_none(), "one refresh per seed");
        copied = Some(incus_refresh(fake, store, body, seeds).0);
        Ok(())
    })?);
    Ok(copied)
}

#[test]
fn staged_inner_offer_is_bound_to_the_selected_seed_and_not_to_the_other_ones() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let seeds = [(A, 1), (B, 2), (C, 3)];
    default_seeds(&fake, &store, &seeds);
    let p = order("shark", C);
    staged(&fake, &store, &p, &seeds, &[A]).unwrap();
    assert_eq!(volume_seeds(&store, STAGE), [A, B, C]);
    let before = store.source(&p).unwrap();
    let before_calls = fake.calls().len();
    let receipt = store.stage(&p, &before, Some(&[A.into()])).unwrap();
    assert_eq!(receipt.inner_transfer, REFRESH);
    let reopen = |p: &Plan, receipt: &StagedInner| {
        store
            .reopen_inner(p, receipt)
            .map(|(name, mode, lease)| (name, mode, lease.is_some()))
    };
    assert_eq!(reopen(&p, &receipt).unwrap(), (STAGE.into(), REFRESH, true));
    assert!(
        fake.calls()[before_calls..]
            .iter()
            .all(|c| c.method == "GET")
    );

    // Another destination's ancestor is no part of this generation.
    store
        .local
        .volume_snapshot_delete("nested", "pool", STAGE, A, deadline(5))
        .unwrap();
    assert!(reopen(&p, &receipt).is_ok());
    assert_eq!(
        reopen(&order("shark", C), &receipt).unwrap_err().code(),
        INVALID
    );
    let path = volume_path(STAGE);
    let complete = fake.doc(&path).unwrap();
    let mut meta = complete.clone();
    meta["config"]["user.orbit.replica_incomplete"] = json!("true");
    fake.insert(&path, meta);
    assert_eq!(reopen(&p, &receipt).unwrap_err().code(), INVALID);
    fake.insert(&path, complete);
    // A retake of the seed, and a newer seed, each make the receipt stale.
    let seed = store.path(Part::Inner, STAGE, C);
    let taken = fake.doc(&seed).unwrap();
    let mut retake = taken.clone();
    retake["created_at"] = json!("2026-01-04T00:00:00Z");
    fake.insert(&seed, retake);
    assert_eq!(
        reopen(&p, &receipt).unwrap_err().code(),
        "instance.replica_stale"
    );
    fake.insert(&seed, taken);
    assert!(reopen(&p, &receipt).is_ok());
    let mut newer = fake.doc(&seed).unwrap();
    newer["name"] = json!(D);
    newer["created_at"] = json!("2026-01-05T00:00:00Z");
    fake.insert(&store.path(Part::Inner, STAGE, D), newer);
    assert_eq!(
        reopen(&p, &receipt).unwrap_err().code(),
        "instance.replica_stale"
    );
}

#[test]
fn one_source_stage_serves_every_destination_and_refreshes_once_per_seed_identity() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let mut seeds = vec![(A, 1), (B, 2), (C, 3)];
    default_seeds(&fake, &store, &seeds);
    let (shark, sabre) = (order("shark", C), order("sabre", C));
    for p in [&shark, &sabre] {
        assert_eq!(Stage::new(&store, p, Side::Source).unwrap().name, STAGE);
    }
    let all = Some(vec![A, B, C]);
    assert_eq!(staged(&fake, &store, &shark, &seeds, &[]).unwrap(), all);
    assert_eq!(staged(&fake, &store, &sabre, &seeds, &[]).unwrap(), None);
    let meta = fake.doc(&volume_path(STAGE)).unwrap();
    assert_eq!(
        meta["config"]["user.orbit.replica_stage"],
        json!(["source", 1, "one"]).to_string()
    );

    // The same commit retaken: the name stays and the snapshot is another one.
    seeds[2].1 = 4;
    default_seeds(&fake, &store, &seeds);
    let retake = Some(vec![C]);
    assert_eq!(staged(&fake, &store, &shark, &seeds, &[B]).unwrap(), retake);
    assert_eq!(staged(&fake, &store, &sabre, &seeds, &[B]).unwrap(), None);
    // The stage's copy has the time by the second.
    let live = store.path(Part::Inner, "inner-1", C);
    let mut precise = fake.doc(&live).unwrap();
    precise["created_at"] = json!("2026-01-04T00:00:00.123456789Z");
    fake.insert(&live, precise);
    assert_eq!(staged(&fake, &store, &shark, &seeds, &[B]).unwrap(), retake);
    assert_eq!(staged(&fake, &store, &sabre, &seeds, &[B]).unwrap(), None);
    // The recorded identity decides, even when a retake falls into the same second.
    let mut same_time = fake.doc(&live).unwrap();
    same_time["config"]["volatile.uuid"] = json!("another");
    fake.insert(&live, same_time);
    assert_eq!(staged(&fake, &store, &sabre, &seeds, &[B]).unwrap(), retake);
    assert_eq!(staged(&fake, &store, &shark, &seeds, &[B]).unwrap(), None);
}

#[test]
fn source_stage_keeps_every_ancestor_still_there_and_the_newest_earlier_seed() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let seeds = [(A, 1), (B, 2), (C, 3), (D, 4), (E, 5)];
    default_seeds(&fake, &store, &seeds);
    let p = order("shark", E);
    for (ancestors, kept) in [
        (vec![A, B], vec![A, B, D, E]),
        (vec![], vec![D, E]),
        (vec![A, "seed-0000000", "other", E], vec![A, D, E]),
    ] {
        let stage = Stage::new(&store, &p, Side::Source).unwrap();
        stage.remove().unwrap();
        staged(&fake, &store, &p, &seeds, &ancestors).unwrap();
        assert_eq!(volume_seeds(&store, STAGE), kept, "{ancestors:?}");
    }

    // A destination more than five seeds behind: its ancestor left the default and so the stage. The rest stays.
    let seeds = [(B, 2), (C, 3), (D, 4), (E, 5), (F, 6)];
    default_seeds(&fake, &store, &seeds);
    let sent = staged(&fake, &store, &order("shark", F), &seeds, &[A, E]).unwrap();
    assert_eq!(sent, Some(vec![F]));
    assert_eq!(volume_seeds(&store, STAGE), [E, F]);
}

#[test]
fn an_older_order_never_takes_the_stage_back_from_a_newer_seed() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let seeds = [(A, 1), (B, 2)];
    default_seeds(&fake, &store, &seeds);
    staged(&fake, &store, &order("shark", B), &seeds, &[]).unwrap();
    let late = order("sabre", A);
    let before = fake.calls().len();
    let error = staged(&fake, &store, &late, &seeds, &[]).unwrap_err();
    assert_eq!(error.code(), "instance.replica_stale");
    assert!(fake.calls()[before..].iter().all(|c| c.method == "GET"));
    // A seed the default no longer has does not block it.
    default_seeds(&fake, &store, &seeds[..1]);
    staged(&fake, &store, &late, &seeds[..1], &[]).unwrap();
    assert_eq!(volume_seeds(&store, STAGE), [A]);
}

#[test]
fn the_size_guard_runs_before_reuse_and_growth_rebuilds_the_shared_stage_once() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let seeds = [(A, 1), (B, 2)];
    default_seeds(&fake, &store, &seeds);
    let (mut shark, mut sabre) = (order("shark", B), order("sabre", B));
    staged(&fake, &store, &shark, &seeds, &[]).unwrap();
    let identity = store.source(&shark).unwrap().inner.unwrap();
    let resize = |target: &str, size: &str| {
        let mut meta = fake.doc(target).unwrap();
        meta["config"]["size"] = json!(size);
        fake.insert(target, meta);
    };
    // The complete, matching stage is not even considered for a seed the plan would shrink.
    let seed = store.path(Part::Inner, "inner-1", B);
    let original = fake.doc(&seed).unwrap();
    resize(&seed, "70GiB");
    let before = fake.calls().len();
    let refused = Stage::new(&store, &shark, Side::Source)
        .unwrap()
        .source_with(&identity, &[], |_, _| panic!("no copy"))
        .unwrap_err();
    assert_eq!(refused.code(), "instance.replica_size");
    assert!(fake.calls()[before..].iter().all(|c| c.method == "GET"));
    fake.insert(&seed, original);

    for p in [&mut shark, &mut sabre] {
        p.nested.as_mut().unwrap().inner_size = Some("80GiB".into());
    }
    resize(&volume_path("inner-1"), "80GiB");
    let all = Some(vec![A, B]);
    assert_eq!(staged(&fake, &store, &shark, &seeds, &[]).unwrap(), all);
    assert_eq!(staged(&fake, &store, &sabre, &seeds, &[]).unwrap(), None);
}

#[test]
fn source_recovers_from_a_guid_mismatch_once_and_refuses_a_missing_seed() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let p = plan();
    let stage = Stage::new(&store, &p, Side::Source).unwrap();
    let path = volume_path(STAGE);
    stage
        .copy_local("identity", &[], |body| {
            let others = [("other", 1), ("next-3333333", 2), ("prev-4444444", 3)];
            put_receive(&fake, body, &others);
            // A newer seed than the requested one never stays.
            put_receive(&fake, body, &[(&p.snapshot, 4), (F, 5)]);
            Ok(())
        })
        .unwrap();
    assert_eq!(volume_seeds(&store, STAGE), [p.snapshot.as_str()]);
    let mut attempts = Vec::new();
    stage
        .copy_local("identity", &[], |body| {
            attempts.push(body["source"]["refresh"].clone());
            if attempts.len() == 1 {
                return Err(orbit_incus::Failure {
                    code: "incus.guid_mismatch",
                    detail: String::new(),
                });
            }
            assert!(fake.doc(&path).is_none());
            put_receive(&fake, body, &[(&p.snapshot, 3)]);
            Ok(())
        })
        .unwrap();
    assert_eq!(attempts, [true, false]);
    assert!(
        stage.copy_local("identity", &[], |_| Ok(())).is_err(),
        "missing requested seed must never be offered"
    );
}

#[test]
fn divergent_destinations_receive_from_one_stage_and_drop_the_seeds_of_others() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let seeds = [(A, 1), (B, 2), (C, 3), (D, 4)];
    // What the destination holds, its last verified seed, the stage's seeds, what Incus sends and what stays.
    type Case<'a> = (
        &'a [(&'a str, u8)],
        Option<&'a str>,
        &'a [(&'a str, u8)],
        &'a [&'a str],
        &'a [&'a str],
    );
    let cases: [Case; 6] = [
        // Behind: every seed since its ancestor arrives, and those of other destinations go.
        (&[(A, 1)], Some(A), &seeds, &[B, C, D], &[A, D]),
        // Ahead of the oldest ancestor on the stage, which is excluded and not sent.
        (&[(C, 3)], Some(C), &seeds, &[D], &[C, D]),
        // Received C without publishing it: Incus continues from C, and A stays its verified seed.
        (&[(A, 1), (C, 3)], Some(A), &seeds, &[D], &[A, D]),
        // Its ancestor is gone from a rebuilt stage: a full copy instead of a failure.
        (&[(A, 1)], Some(A), &seeds[2..], &[C, D], &[C, D]),
        // The ancestor was retaken under the same name.
        (&[(B, 9)], Some(B), &seeds, &[A, B, C, D], &[B, D]),
        // An older Hub names no ancestor.
        (&[(B, 2)], None, &seeds, &[C, D], &[C, D]),
    ];
    for (held, base, offered, sent, kept) in cases {
        let p = order("sabre", D);
        let stage = Stage::new(&store, &p, Side::Destination).unwrap();
        stage.remove().unwrap();
        // The fake keeps the snapshots of a deleted volume.
        for (old, _) in seeds {
            store
                .local
                .volume_snapshot_delete("nested", "pool", &stage.name, old, deadline(5))
                .unwrap();
        }
        let mut body = stage.receiver(false);
        body["config"]
            .as_object_mut()
            .unwrap()
            .remove("user.orbit.replica_incomplete");
        put_receive(&fake, &body, held);
        stage
            .receive(base, |_, body| {
                assert_eq!(incus_refresh(&fake, &store, body, offered).0, sent);
                Ok(())
            })
            .unwrap();
        assert_eq!(volume_seeds(&store, &stage.name), kept, "{held:?} {base:?}");
        let clone = fake
            .doc(&volume_path(&replica::volume(p.generation)))
            .unwrap();
        assert_eq!(clone["source"]["name"], format!("inner-stage-1/{D}"));
    }
}

/// An Incus that holds every wait on an operation until [`Self::finish`].
struct SlowIncus {
    socket: String,
    waiting: std::sync::mpsc::Receiver<std::os::unix::net::UnixStream>,
    _dir: tempfile::TempDir,
}

impl SlowIncus {
    fn new() -> Self {
        use std::io::{BufRead, BufReader, Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("incus");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let (send, waiting) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().map_while(Result::ok) {
                let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
                let request = lines.next().unwrap_or_default();
                lines.take_while(|line| !line.is_empty()).for_each(drop);
                if request.contains("/wait") {
                    if send.send(stream).is_err() {
                        return;
                    }
                } else {
                    let body = json!({"type":"sync","metadata":{}});
                    let _ = write!(stream, "HTTP/1.0 200 OK\r\n\r\n{body}");
                }
            }
        });
        Self {
            socket: path.to_str().unwrap().into(),
            waiting,
            _dir: dir,
        }
    }

    fn finish(&self, status: u16) {
        use std::io::Write;
        let mut stream = self.waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        let body = json!({"type":"sync","metadata":{"status_code":status,"err":"synthetic"}});
        write!(stream, "HTTP/1.0 200 OK\r\n\r\n{body}").unwrap();
    }

    fn store(&self) -> Store {
        let mut store = Store::storage(&crate::executor::tests::ctx(), true);
        store.local = Local::at(&self.socket);
        store.socket = Some(self.socket.clone());
        store
    }
}

fn free(store: &Store) -> bool {
    match Lease::take(store, &order("probe", C), Duration::ZERO) {
        Ok(_) => true,
        Err(error) => {
            assert_eq!(error.code(), "instance.replica_busy");
            false
        }
    }
}

#[test]
fn the_source_stage_stays_with_one_generation_from_staging_to_the_end_of_its_migration() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let seeds = [(A, 1), (B, 2), (C, 3)];
    default_seeds(&fake, &store, &seeds);
    let (shark, sabre) = (order("shark", C), order("sabre", C));
    staged(&fake, &store, &shark, &seeds, &[]).unwrap();
    let expected = store.source(&shark).unwrap();
    let ancestors = Some(&[][..]);

    // Between the staging and the offer, which are separate orders.
    let receipt = store.stage(&shark, &expected, ancestors).unwrap();
    assert!(!free(&store));
    // A failed offer frees it, and so does a failed staging.
    drop(store.reopen_inner(&shark, &receipt).unwrap());
    assert!(free(&store));
    let mut stale = expected.clone();
    stale.inner = Some("0".repeat(64));
    assert!(store.stage(&shark, &stale, ancestors).is_err());
    assert!(free(&store));
    // The combined offer holds it as well, also after an agent restart forgot the staging.
    for direct in [true, false] {
        let (_, mode, lease) = if direct {
            store
                .prepare_inner(&shark, &expected, REFRESH, ancestors)
                .unwrap()
        } else {
            store.reopen_inner(&shark, &receipt).unwrap()
        };
        assert_eq!(mode, REFRESH);
        let lease = lease.unwrap();
        assert!(!free(&store));

        let incus = SlowIncus::new();
        let slow = incus.store();
        let sending = Lease::take(&slow, &shark, Duration::ZERO).unwrap();
        drop(lease);
        let operation = source_op();
        slow.watch(&shark, Part::Inner, &operation, Some(sending));
        assert!(!free(&slow), "Incus still reads the stage");
        let ctx = crate::executor::tests::ctx();
        let wait = Duration::from_millis(10);
        let early = slow.finish_within(&ctx, &shark, Part::Inner, &operation, wait);
        assert_eq!(early.unwrap_err().code(), "incus.operation_timeout");
        assert!(!free(&slow), "a Finish that gave up frees nothing");
        std::thread::scope(|scope| {
            let next = scope.spawn(|| Lease::take(&slow, &sabre, lease::WAIT).map(drop));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!next.is_finished());
            incus.finish(200);
            next.join().unwrap().unwrap();
        });
        slow.finish(&ctx, &shark, Part::Inner, &operation).unwrap();
        assert!(free(&slow));
    }
}

#[test]
fn cancelling_a_generation_frees_only_its_own_stage_once_incus_stopped() {
    let incus = SlowIncus::new();
    let store = incus.store();
    let (shark, sabre) = (order("shark", C), order("sabre", C));
    // Staged but never offered.
    Lease::take(&store, &shark, Duration::ZERO).unwrap().keep();
    store.cancel_send(&sabre).unwrap();
    assert!(!free(&store));
    store.cancel_send(&shark).unwrap();
    assert!(free(&store));

    let operation = source_op();
    let lease = Lease::take(&store, &shark, Duration::ZERO).unwrap();
    store.watch(&shark, Part::Inner, &operation, Some(lease));
    std::thread::scope(|scope| {
        let cancel = scope.spawn(|| store.cancel_send(&shark));
        // The watch and the cancellation both wait. Neither frees the stage before Incus answers.
        let first = incus.waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(!free(&store));
        incus.finish(401);
        cancel.join().unwrap().unwrap();
        drop(first);
    });
    assert!(free(&store));
    relay::close(&crate::executor::tests::ctx().roles, shark.generation, None).unwrap();
}

fn legacy_stage<'a>(store: &'a Store, p: &'a Plan) -> Stage<'a> {
    let stage = Stage::new(store, p, Side::LegacySource).unwrap();
    assert_eq!(stage.name, legacy_stage_name(p.instance_id, &p.destination));
    stage
}

fn legacy_stage_name(id: u64, destination: &str) -> String {
    let hash = format!("{:x}", Sha256::digest(destination));
    format!("inner-stage-src-{id}-{}", &hash[..12])
}

#[test]
fn legacy_cleanup_removes_only_an_owned_per_destination_stage() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let seeds = [(A, 1), (B, 2)];
    default_seeds(&fake, &store, &seeds);
    let (shark, sabre) = (order("shark", B), order("sabre", B));
    staged(&fake, &store, &shark, &seeds, &[]).unwrap();
    let shared = fake.doc(&volume_path(STAGE)).unwrap();
    for p in [&shark, &sabre] {
        put_receive(
            &fake,
            &legacy_stage(&store, p).receiver(false),
            &[(A, 1), (B, 2)],
        );
    }
    let path = volume_path(&legacy_stage(&store, &shark).name);
    let owned = fake.doc(&path).unwrap();
    assert_eq!(
        owned["config"]["user.orbit.replica_stage"],
        json!(["source", 1, "one", "shark"]).to_string()
    );
    let mut foreign = owned.clone();
    foreign["config"]["user.orbit.replica_stage"] = json!(["source", 1, "one"]).to_string().into();
    fake.insert(&path, foreign);
    assert!(legacy_stage(&store, &shark).remove().is_err());
    assert!(fake.doc(&path).is_some());
    fake.insert(&path, owned);
    // Also with the stage in use by a transfer, and repeated after a lost receipt.
    Lease::take(&store, &sabre, Duration::ZERO).unwrap().keep();
    for _ in 0..2 {
        legacy_stage(&store, &shark).remove().unwrap();
        assert!(fake.doc(&path).is_none());
    }
    assert!(
        fake.doc(&volume_path(&legacy_stage(&store, &sabre).name))
            .is_some()
    );
    legacy_stage(&store, &sabre).remove().unwrap();
    assert_eq!(fake.doc(&volume_path(STAGE)).unwrap(), shared);

    // The shared stage goes only while no generation uses it.
    let error = store.remove_source_stage(&shark).unwrap_err();
    assert_eq!(error.code(), "instance.replica_busy");
    assert!(fake.doc(&volume_path(STAGE)).is_some());
    lease::end(&store, &sabre);
    store.remove_source_stage(&shark).unwrap();
    store.remove_source_stage(&shark).unwrap();
    assert!(fake.doc(&volume_path(STAGE)).is_none());
    assert!(free(&store));
}

/// Sends the source stage of `p` to `target` as an Offer, a Pull and a Finish do, over a relay on loopback.
fn send_stage(source: &Store, target: &Store, p: &Plan, ancestors: &[String], base: Option<&str>) {
    let live = source
        .read(
            Part::Inner,
            &nested_fleet::volume(p.instance_id),
            &p.snapshot,
        )
        .unwrap();
    let expected = Identity {
        container: String::new(),
        inner: Some(digest(&live, &p.snapshot).unwrap()),
    };
    let start = Instant::now();
    let (name, mode, lease) = source
        .prepare_inner(p, &expected, REFRESH, Some(ancestors))
        .unwrap();
    assert_eq!(mode, REFRESH);
    let staged = start.elapsed();
    let (operation, secrets) = source
        .local
        .volume_offer(&source.project, &source.pool, &name, deadline(60))
        .unwrap();
    let mut plan = p.clone();
    plan.source_ip = Ipv4Addr::LOCALHOST;
    let listener = std::net::TcpListener::bind((plan.source_ip, 0)).unwrap();
    let (certificate, port) = relay::open(
        listener,
        plan.source_ip,
        (plan.generation, Part::Inner),
        &operation,
        &secrets,
        None,
        &crate::executor::bus::Running::default(),
    )
    .unwrap();
    source.watch(p, Part::Inner, &operation, lease);
    plan.port = port;
    let ticket = Ticket {
        inner_transfer: REFRESH,
        plan: plan.clone(),
        operation: operation.clone(),
        part: Part::Inner,
        certificate,
        port,
        secrets,
        architecture: std::env::consts::ARCH.into(),
        bridge: "10.23.1.1".parse().unwrap(),
    };
    Stage::new(target, &plan, Side::Destination)
        .unwrap()
        .pull(&ticket, base)
        .unwrap();
    source
        .finish(&crate::executor::tests::ctx(), p, Part::Inner, &operation)
        .unwrap();
    eprintln!(
        "{} {}: staged in {staged:?}, received after {:?}",
        p.destination,
        p.snapshot,
        start.elapsed()
    );
}

/// Two destinations of one default on real ZFS, each a project of its own on the same pool. Name a disposable Incus
/// ZFS pool with at least 20 GiB free in `ORBIT_TEST_ZFS_POOL`. Only projects this test makes are changed.
#[test]
#[ignore = "needs an isolated Incus with a ZFS pool, named by ORBIT_TEST_ZFS_POOL"]
fn two_destinations_receive_from_one_stage_on_real_zfs() {
    let pool = std::env::var("ORBIT_TEST_ZFS_POOL").expect("ORBIT_TEST_ZFS_POOL names a ZFS pool");
    let run = Uuid::new_v4().simple().to_string();
    let id = u64::from(u32::from_str_radix(&run[..8], 16).unwrap()) + 1;
    let store = |role: &str| Store {
        local: Local::default(),
        socket: None,
        project: format!("proof-{role}-{}", &run[..8]),
        pool: pool.clone(),
    };
    let (source, shark, sabre) = (store("source"), store("shark"), store("sabre"));
    assert_eq!(source.driver().unwrap(), "zfs");
    let order = |destination: &str, snapshot: &str| {
        let mut p = order(destination, snapshot);
        p.instance_id = id;
        p.nested.as_mut().unwrap().inner_size = Some("2GiB".into());
        p
    };
    let live = nested_fleet::volume(id);
    let post = |path: &str, body: Value| {
        source
            .local
            .change("POST", path, Some(&body), None, deadline(120))
            .unwrap()
    };
    for store in [&source, &shark, &sabre] {
        post(
            "/1.0/projects",
            json!({"name":store.project,"config":{"features.storage.volumes":"true"}}),
        );
    }
    let proof = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let p = order("shark", A);
        let config =
            super::super::nested::volume_config("zfs", p.nested.as_ref().unwrap()).unwrap();
        post(
            &format!(
                "/1.0/storage-pools/{pool}/volumes/custom?project={}",
                source.project
            ),
            json!({"name":live,"type":"custom","content_type":"filesystem","config":config}),
        );
        let take = |name: &str, content: &'static str| {
            volume_file(&pool, &source.project, &live, Some(content));
            // Incus compares snapshot times by the second.
            std::thread::sleep(Duration::from_millis(1100));
            source
                .local
                .volume_snapshot_create(&source.project, &pool, &live, name, deadline(60))
                .unwrap();
        };
        let seeds = |store: &Store, volume: &str| {
            let mut seeds = store
                .local
                .volume_snapshot_list(&store.project, &pool, volume, deadline(30))
                .unwrap();
            seeds.sort();
            seeds
        };
        let stage = format!("inner-stage-src-{id}");
        let received = |store: &Store, p: &Plan| {
            volume_file(&pool, &store.project, &replica::volume(p.generation), None)
        };
        let names = |list: &[&str]| list.iter().map(|&s| s.to_owned()).collect::<Vec<_>>();

        // Both destinations at once: one refresh, then one send after the other.
        take(A, "one");
        let (one, two) = (order("shark", A), order("sabre", A));
        std::thread::scope(|scope| {
            scope.spawn(|| send_stage(&source, &shark, &one, &[], None));
            scope.spawn(|| send_stage(&source, &sabre, &two, &[], None));
        });
        assert_eq!(received(&shark, &one), b"one");
        assert_eq!(received(&sabre, &two), b"one");
        let mut volumes = source
            .local
            .volume_names(&source.project, &pool, deadline(30))
            .unwrap();
        volumes.sort();
        assert_eq!(volumes, [live.clone(), stage.clone()]);

        // Their histories diverge. The stage keeps both ancestors and each destination only its own.
        take(B, "two");
        let p = order("shark", B);
        send_stage(&source, &shark, &p, &names(&[A]), Some(A));
        take(C, "three");
        let ancestors = names(&[A, B]);
        for (store, base) in [(&shark, B), (&sabre, A)] {
            let name = if base == B { "shark" } else { "sabre" };
            let p = order(name, C);
            send_stage(&source, store, &p, &ancestors, Some(base));
            assert_eq!(received(store, &p), b"three");
            assert_eq!(seeds(store, &format!("inner-stage-{id}")), [base, C]);
        }
        assert_eq!(seeds(&source, &stage), [A, B, C]);

        // The same commit retaken under the same name reaches both.
        source
            .local
            .volume_snapshot_delete(&source.project, &pool, &live, C, deadline(60))
            .unwrap();
        take(C, "again");
        for (name, store) in [("shark", &shark), ("sabre", &sabre)] {
            let p = order(name, C);
            send_stage(&source, store, &p, &names(&[C]), None);
            assert_eq!(received(store, &p), b"again");
        }

        // The seeds the destinations hold are gone, and a rebuilt stage still serves both.
        take(D, "four");
        for old in [A, B, C] {
            source
                .local
                .volume_snapshot_delete(&source.project, &pool, &live, old, deadline(60))
                .unwrap();
        }
        source.remove_source_stage(&order("shark", D)).unwrap();
        for (name, store) in [("shark", &shark), ("sabre", &sabre)] {
            let p = order(name, D);
            send_stage(&source, store, &p, &names(&[C]), Some(C));
            assert_eq!(received(store, &p), b"four");
        }

        // Legacy removal takes the per-destination volume alone.
        let p = order("shark", D);
        let legacy = legacy_stage_name(id, "shark");
        let mut body = Stage::new(&source, &p, Side::LegacySource)
            .unwrap()
            .receiver(false);
        body.as_object_mut().unwrap().remove("source");
        post(
            &format!(
                "/1.0/storage-pools/{pool}/volumes/custom?project={}",
                source.project
            ),
            body,
        );
        assert!(source.has_volume(&legacy).unwrap());
        Stage::new(&source, &p, Side::LegacySource)
            .unwrap()
            .remove()
            .unwrap();
        assert!(!source.has_volume(&legacy).unwrap());
        assert!(source.has_volume(&stage).unwrap());
        source.remove_source_stage(&p).unwrap();
        assert!(!source.has_volume(&stage).unwrap());
    }));
    for store in [&shark, &sabre, &source] {
        for name in store
            .local
            .volume_names(&store.project, &pool, deadline(30))
            .unwrap()
        {
            orbit_incus::volume_ensure(&VolumeRequest {
                project: store.project.clone(),
                pool: pool.clone(),
                name,
                state: State::Absent,
                timeout_ms: 120_000,
                with_snapshots: true,
                ..Default::default()
            })
            .unwrap();
        }
        store
            .local
            .change::<Value>(
                "DELETE",
                &format!("/1.0/projects/{}", store.project),
                None,
                None,
                deadline(60),
            )
            .unwrap();
    }
    if let Err(e) = proof {
        std::panic::resume_unwind(e);
    }
}

#[test]
fn an_older_hubs_order_gets_the_selected_snapshot_and_no_untracked_stage() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    default_seeds(&fake, &store, &[(A, 1), (B, 2)]);
    let p = order("shark", B);
    let expected = store.source(&p).unwrap();
    let (name, mode, lease) = store.prepare_inner(&p, &expected, REFRESH, None).unwrap();
    assert_eq!(name, replica::volume(p.generation));
    assert!(mode.is_none() && lease.is_none());
    // The fake gives a new snapshot no time.
    let snapshot = store.path(Part::Inner, &name, B);
    let mut meta = fake.doc(&snapshot).unwrap();
    meta["created_at"] = json!("2026-01-03T00:00:00Z");
    fake.insert(&snapshot, meta);
    let (_, receipt) = store.staged_inner(&p, mode).unwrap();
    let (volume, mode, lease) = store.reopen_inner(&p, &receipt).unwrap();
    assert_eq!((volume, mode), (name.clone(), None));
    assert!(lease.is_none() && free(&store));
    assert_eq!(volume_seeds(&store, &name), [B]);
    assert!(fake.doc(&volume_path(STAGE)).is_none());
}

#[test]
fn destination_reuses_numeric_size_replaces_bad_bases_and_clones_only_the_seed() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let mut p = plan();
    let path = volume_path("inner-stage-1");
    for scenario in ["missing", "normalized", "incompatible", "incomplete"] {
        p.generation = Uuid::new_v4();
        let stage = Stage::new(&store, &p, Side::Destination).unwrap();
        if let Some(mut meta) = fake.doc(&path) {
            let config = &mut meta["config"];
            match scenario {
                "normalized" => {
                    config["size"] = json!(
                        orbit_incus::parse_size_bytes(config["size"].as_str().unwrap())
                            .unwrap()
                            .to_string()
                    )
                }
                "incompatible" => config["size"] = json!("1MiB"),
                "incomplete" => config["user.orbit.replica_incomplete"] = json!("true"),
                _ => panic!("unexpected base"),
            }
            fake.insert(&path, meta);
        }
        stage
            .receive(None, |_, body| {
                let refresh = scenario == "normalized";
                assert_eq!(body["source"]["refresh"], refresh);
                assert_eq!(body["config"]["user.orbit.replica_incomplete"], "true");
                assert_eq!(fake.doc(&path).is_some(), refresh);
                if refresh {
                    assert!(
                        fake.doc(&volume_path(&format!(
                            "{}/snapshots/{}",
                            stage.name, p.snapshot
                        )))
                        .is_none()
                    );
                    assert_eq!(
                        fake.doc(&path).unwrap()["config"]["user.orbit.replica_incomplete"],
                        "true"
                    );
                }
                put_receive(&fake, body, &[(&p.snapshot, 3)]);
                Ok(())
            })
            .unwrap();
        let name = replica::volume(p.generation);
        let clone = fake.doc(&volume_path(&name)).unwrap();
        assert_eq!(clone["source"]["name"], "inner-stage-1/seed-abc1234");
        assert_eq!(clone["source"]["volume_only"], true);
        assert_eq!(clone["config"][MARK], p.generation.to_string());
        assert!(clone["config"].get("user.orbit.replica_stage").is_none());
        assert!(
            store
                .local
                .volume_snapshot_list("nested", "pool", &name, deadline(5))
                .unwrap()
                .is_empty()
        );
    }
    let stage = Stage::new(&store, &p, Side::Destination).unwrap();
    assert!(stage.receive(None, |_, _| Err(invalid())).is_err());
    assert_eq!(
        fake.doc(&path).unwrap()["config"]["user.orbit.replica_incomplete"],
        "true"
    );
    stage.remove().unwrap();
    stage.remove().unwrap();
    assert!(fake.doc(&path).is_none());
}

#[test]
fn foreign_attached_or_uncertain_stages_are_never_changed_or_removed() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let p = plan();
    let stage = Stage::new(&store, &p, Side::Destination).unwrap();
    let path = volume_path(&stage.name);
    let mut base = Value::Null;
    stage
        .receive(None, |_, body| {
            base = body.clone();
            Err(invalid())
        })
        .unwrap_err();
    for (owner, used) in [
        (json!("foreign"), json!([])),
        (Value::Null, json!([])),
        (
            base["config"]["user.orbit.replica_stage"].clone(),
            json!(["busy"]),
        ),
        (
            base["config"]["user.orbit.replica_stage"].clone(),
            Value::Null,
        ),
    ] {
        let mut meta = base.clone();
        meta["config"]["user.orbit.replica_stage"] = owner;
        meta["used_by"] = used;
        fake.insert(&path, meta);
        assert!(
            stage
                .receive(None, |_, _| panic!("must refuse before receive"))
                .is_err()
        );
        assert!(stage.remove().is_err());
    }
    assert!(fake.calls().iter().all(|c| c.method == "GET"));
}

const ROOT_STAGE: &str = "replica-stage-1-7692c3ad3540-build"; // SHA-256 prefix of "one"

fn root_request(store: &Store, p: &Plan) -> Value {
    let ticket = test_ticket(p, Part::Container);
    store
        .pull_request(p, Part::Container, &ticket, &ticket.operation, "zfs")
        .unwrap()
        .1
}

#[test]
fn root_refresh_recovers_interruption_and_clones_only_the_explicit_snapshot() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let mut p = plan();
    p.nested = None;
    let path = &format!("/1.0/instances/{ROOT_STAGE}?project=nested");
    let owner = "user.orbit.replica_stage";
    let incomplete = "user.orbit.replica_incomplete";
    for (refresh, interrupt) in [(false, false), (true, true), (false, false), (true, false)] {
        p.generation = Uuid::new_v4();
        let name = replica::container(p.generation);
        let snap = format!("replica-{}", p.generation.simple());
        let target = format!("/1.0/instances/{name}?project=nested");
        let stage = root::Stage::new(&store, &p);
        let receive = |body: &Value| {
            assert_eq!(body["source"]["refresh"], refresh);
            assert_eq!(body["source"]["instance_only"], true);
            assert_eq!(body["architecture"], std::env::consts::ARCH);
            assert_eq!(body["config"][incomplete], "true");
            assert!(body["config"].get(MARK).is_none());
            assert_eq!(fake.doc(path).is_some(), refresh);
            if refresh {
                assert_eq!(fake.doc(path).unwrap()["config"][incomplete], "true");
            }
            if interrupt {
                return Err(invalid());
            }
            let mut actual = body.clone();
            actual["status"] = json!("Stopped");
            actual["config"].as_object_mut().unwrap().remove(incomplete);
            fake.insert(path, actual);
            Ok(())
        };
        let clone_snapshot = |body: &Value| {
            let expected = json!({
                "type": "copy",
                "source": format!("{ROOT_STAGE}/{snap}"),
                "instance_only": true
            });
            assert_eq!(body["source"], expected);
            assert!(
                fake.doc(&store.path(Part::Container, ROOT_STAGE, &snap))
                    .is_some()
            );
            let stage = fake.doc(path).unwrap();
            assert_eq!(stage["config"][incomplete], "true");
            let mut clone = body.clone();
            clone["status"] = json!("Stopped");
            for key in [owner, incomplete] {
                clone["config"][key] = stage["config"][key].clone();
            }
            fake.insert(&target, clone);
            fake.insert(
                &format!("/1.0/instances/{name}/snapshots?project=nested"),
                json!([]),
            );
            Ok(())
        };
        let result = stage.receive(root_request(&store, &p), receive, clone_snapshot);
        assert_eq!(result.is_err(), interrupt, "{result:?}");
        let base = fake.doc(path).unwrap();
        assert_eq!(base["config"].get(incomplete).is_some(), interrupt);
        assert!(
            fake.doc(&store.path(Part::Container, ROOT_STAGE, &snap))
                .is_none()
        );
        if !interrupt {
            let clone = fake.doc(&target).unwrap();
            assert_eq!(clone["config"][MARK], p.generation.to_string());
            assert_eq!(clone["config"][BRIDGE], "10.23.1.1");
            assert_eq!(base["config"][BRIDGE], clone["config"][BRIDGE]);
            assert!(
                clone["config"].get(owner).is_none() && clone["config"].get(incomplete).is_none()
            );
        }
    }
    let stage = root::Stage::new(&store, &p);
    stage.remove().unwrap();
    stage.remove().unwrap();
    assert!(fake.doc(path).is_none());
}

#[test]
fn root_stage_never_changes_a_foreign_running_or_incompatible_container() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let p = plan();
    let stage = root::Stage::new(&store, &p);
    let path = &format!("/1.0/instances/{ROOT_STAGE}?project=nested");
    for (pointer, value) in [
        ("/config/user.orbit.replica_stage", json!("foreign")),
        ("/status", json!("Running")),
        ("/profiles", json!(["default"])),
        ("/devices/root/pool", json!("other")),
        ("/devices/root/size", json!("2GiB")),
        ("/config/security.idmap.isolated", json!("false")),
        ("/config/boot.autostart", json!("true")),
        (
            "/devices",
            json!({"root":{"type":"disk","path":"/","pool":"pool","size":"40GiB"},"host":{"type":"disk"}}),
        ),
    ] {
        let mut meta = root_request(&store, &p);
        meta["name"] = json!(ROOT_STAGE);
        meta["status"] = json!("Stopped");
        meta["config"].as_object_mut().unwrap().remove(MARK);
        meta["config"]["user.orbit.replica_stage"] =
            json!(json!(["destination", 1, "one", "two"]).to_string());
        meta["config"]["user.orbit.replica_incomplete"] = json!("true");
        *meta.pointer_mut(pointer).unwrap() = value;
        fake.insert(path, meta.clone());
        assert!(
            stage
                .receive(
                    root_request(&store, &p),
                    |_| panic!("unexpected receive"),
                    |_| panic!("unexpected clone")
                )
                .is_err()
        );
        assert!(stage.remove().is_err());
        assert_eq!(fake.doc(path).unwrap(), meta);
    }
    assert!(fake.calls().iter().all(|c| c.method == "GET"));
}

#[test]
fn root_stages_from_different_sources_coexist_until_move_cleanup() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let mut before = plan();
    before.instance_id = u64::MAX;
    let mut after = before.clone();
    after.source = "three".into();
    after.generation = Uuid::new_v4();
    let allocate = |p: &Plan| {
        let mut path = String::new();
        root::Stage::new(&store, p)
            .receive(
                root_request(&store, p),
                |body| {
                    let name = body["name"].as_str().unwrap();
                    assert!(name.len() <= 63 && name.ends_with("-build"));
                    let middle = name
                        .strip_prefix("replica-")
                        .unwrap()
                        .strip_suffix("-build")
                        .unwrap();
                    assert!(Uuid::parse_str(middle).is_err());
                    assert_eq!(body["source"]["refresh"], false);
                    path = format!("/1.0/instances/{name}?project=nested");
                    let mut meta = body.clone();
                    meta["status"] = json!("Stopped");
                    fake.insert(&path, meta);
                    Err(invalid()) // Leave the owned receiver behind, as on interruption.
                },
                |_| unreachable!(),
            )
            .unwrap_err();
        assert!(fake.doc(&path).is_some());
        path
    };
    let old = allocate(&before);
    let new = allocate(&after);
    assert_ne!(old, new);
    root::Stage::new(&store, &before).remove().unwrap();
    assert!(fake.doc(&old).is_none());
    assert!(fake.doc(&new).is_some());
    root::Stage::new(&store, &after).remove().unwrap();
}

#[test]
fn finish_holds_the_relay_until_incus_answers_even_on_failure() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let ctx = crate::executor::tests::ctx();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("incus");
    let incus = UnixListener::bind(&socket).unwrap();
    let mut store = Store::storage(&ctx, false);
    store.local = Local::at(socket.to_str().unwrap());
    for status in [200, 400] {
        let p = plan();
        let ticket = test_ticket(&p, Part::Container);
        let running = crate::executor::bus::Running::default();
        let ip = Ipv4Addr::LOCALHOST;
        let listener = std::net::TcpListener::bind((ip, 0)).unwrap();
        relay::open(
            listener,
            ip,
            (p.generation, Part::Container),
            &ticket.operation,
            &ticket.secrets,
            None,
            &running,
        )
        .unwrap();
        let result = std::thread::scope(|scope| {
            let finish = scope.spawn(|| store.finish(&ctx, &p, Part::Container, &ticket.operation));
            let (mut stream, _) = incus.accept().unwrap();
            let mut lines = BufReader::new(&stream).lines().map(Result::unwrap);
            assert!(
                lines
                    .next()
                    .unwrap()
                    .starts_with(&format!("GET {}/wait?", ticket.operation))
            );
            lines.take_while(|line| !line.is_empty()).for_each(drop);
            assert_eq!(running.relays_now(), 1);
            let body = json!({"type":"sync","metadata":{"status_code":status,"err":"wss://host?secret=private"}});
            write!(stream, "HTTP/1.0 200 OK\r\n\r\n{body}").unwrap();
            drop(stream);
            finish.join().unwrap()
        });
        assert_eq!(running.relays_now(), 0);
        if status == 200 {
            result.unwrap();
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code(), "incus.api_failed");
            assert_eq!(
                error.message(),
                "incus.api_failed: snapshot migration failed (operation failed)"
            );
        }
    }
}

fn source_op() -> String {
    format!("/1.0/operations/{}", Uuid::new_v4())
}

fn waits(fake: &orbit_incus::fake::Fake) -> usize {
    fake.calls()
        .iter()
        .filter(|c| c.target.contains("/wait"))
        .count()
}

#[test]
fn finish_reads_the_source_result_after_incus_forgot_the_operation() {
    let ctx = crate::executor::tests::ctx();
    let fake = orbit_incus::fake::Fake::new();
    let mut store = Store::storage(&ctx, false);
    store.local = Local::at(&fake.socket());
    let failed = orbit_incus::Failure {
        code: "incus.api_failed",
        detail: "snapshot migration failed (operation failed)".into(),
    };
    for outcome in [Ok(()), Err(failed.clone())] {
        let (p, operation) = (plan(), source_op());
        // The streams ended (no relay is active) and Incus already deleted the operation.
        let gone = store.local.finish_migration(&operation, deadline(5));
        assert_eq!(gone.unwrap_err().code, orbit_incus::OPERATION_GONE);
        let cached = outcome.clone();
        relay::watch((p.generation, Part::Container), &operation, move || cached);
        let before = waits(&fake);
        let result = store.finish(&ctx, &p, Part::Container, &operation);
        assert_eq!(waits(&fake), before);
        match outcome {
            Ok(()) => result.unwrap(),
            Err(_) => assert_eq!(
                result.unwrap_err().message(),
                "incus.api_failed: snapshot migration failed (operation failed)"
            ),
        }
        // Consumed: a repeated or post-restart Finish asks Incus, and a 404 is no success.
        let again = store
            .finish(&ctx, &p, Part::Container, &operation)
            .unwrap_err();
        assert_eq!(again.code(), orbit_incus::OPERATION_GONE);
        assert_eq!(waits(&fake), before + 1);
    }
}

#[test]
fn finish_waits_for_a_running_source_then_closes_the_relay() {
    let ctx = crate::executor::tests::ctx();
    let store = Store::storage(&ctx, false);
    let p = plan();
    let ticket = test_ticket(&p, Part::Container);
    let running = crate::executor::bus::Running::default();
    let ip = Ipv4Addr::LOCALHOST;
    let listener = std::net::TcpListener::bind((ip, 0)).unwrap();
    let (op, secrets) = (&ticket.operation, &ticket.secrets);
    relay::open(
        listener,
        ip,
        (p.generation, Part::Container),
        op,
        secrets,
        None,
        &running,
    )
    .unwrap();
    let (done, result) = std::sync::mpsc::channel();
    relay::watch((p.generation, Part::Container), op, move || {
        result.recv().unwrap()
    });
    std::thread::scope(|scope| {
        let finish = scope.spawn(|| store.finish(&ctx, &p, Part::Container, op));
        assert!(!finish.is_finished());
        assert_eq!(running.relays_now(), 1);
        done.send(Err(orbit_incus::Failure {
            code: "incus.api_failed",
            detail: "snapshot migration failed (cancelled)".into(),
        }))
        .unwrap();
        let error = finish.join().unwrap().unwrap_err();
        assert_eq!(
            error.message(),
            "incus.api_failed: snapshot migration failed (cancelled)"
        );
    });
    assert_eq!(running.relays_now(), 0);
}

#[test]
fn finish_refuses_a_foreign_operation_and_keeps_the_wait() {
    let ctx = crate::executor::tests::ctx();
    let store = Store::storage(&ctx, false);
    let (p, operation) = (plan(), source_op());
    relay::watch((p.generation, Part::Container), &operation, || Ok(()));
    let foreign = store
        .finish(&ctx, &p, Part::Container, &source_op())
        .unwrap_err();
    assert_eq!(foreign.code(), INVALID);
    store.finish(&ctx, &p, Part::Container, &operation).unwrap();
}

#[test]
fn a_timed_out_finish_keeps_the_wait_until_terminal_cleanup() {
    let ctx = crate::executor::tests::ctx();
    let fake = orbit_incus::fake::Fake::new();
    let mut store = Store::storage(&ctx, false);
    store.local = Local::at(&fake.socket());
    let (p, operation) = (plan(), source_op());
    let (done, result) = std::sync::mpsc::channel::<()>();
    relay::watch((p.generation, Part::Container), &operation, move || {
        result.recv().unwrap_err();
        Ok(())
    });
    let tiny = Duration::from_millis(10);
    let error = store
        .finish_within(&ctx, &p, Part::Container, &operation, tiny)
        .unwrap_err();
    assert_eq!(error.code(), "incus.operation_timeout");
    let kept = relay::settled((p.generation, Part::Container), &operation, Duration::ZERO).unwrap();
    assert!(matches!(kept, relay::Source::Running));
    relay::close(&ctx.roles, p.generation, None).unwrap();
    let left = relay::settled((p.generation, Part::Container), &operation, Duration::ZERO).unwrap();
    assert!(matches!(left, relay::Source::Unwatched));
    drop(done); // The source ends after cleanup and records nothing.
    assert_eq!(waits(&fake), 0);
}

#[test]
fn source_waits_expire_and_stay_bounded() {
    let now = Instant::now();
    let entry = |state, started| relay::WaitEntry::test(&source_op(), state, started);
    let mut waiters = BTreeMap::new();
    waiters.insert((Uuid::new_v4(), Part::Container), entry(Some(now), now));
    let expired = (Uuid::new_v4(), Part::Container);
    waiters.insert(expired, entry(Some(now), now));
    relay::prune(&mut waiters, now + Duration::from_secs(3599));
    assert_eq!(waiters.len(), 2);
    relay::prune(&mut waiters, now + Duration::from_secs(3600));
    assert!(waiters.is_empty());

    let later = now + Duration::from_secs(1);
    let (pending, oldest_done) = (
        (Uuid::new_v4(), Part::Container),
        (Uuid::new_v4(), Part::Container),
    );
    waiters.insert(pending, entry(None, now));
    waiters.insert(oldest_done, entry(Some(now), now));
    while waiters.len() < 256 {
        waiters.insert((Uuid::new_v4(), Part::Container), entry(Some(later), now));
    }
    relay::prune(&mut waiters, later);
    assert_eq!(waiters.len(), 255);
    assert!(!waiters.contains_key(&oldest_done) && waiters.contains_key(&pending));

    let mut waiters: BTreeMap<_, _> = (0..256)
        .map(|i| {
            (
                (Uuid::new_v4(), Part::Container),
                entry(None, later + Duration::from_secs(i)),
            )
        })
        .collect();
    waiters.insert(pending, entry(None, now));
    relay::prune(&mut waiters, later);
    assert_eq!(waiters.len(), 255);
    assert!(!waiters.contains_key(&pending));
}

/// A verified pair on the destination. A refresh can retake the same seed under a new generation.
pub(in crate::executor::instance) fn task_replica(fake: &orbit_incus::fake::Fake) -> Verified {
    let store = stage_store(fake);
    let p = plan();
    let name = replica::container(p.generation);
    fake.insert(
        &format!("/1.0/instances/{name}?project=nested"),
        json!({"status":"Stopped","config":{(MARK):p.generation}}),
    );
    let seed = json!({"name":p.snapshot, "created_at":"2026-01-01T00:00:00Z", "config":{}});
    fake.insert(
        &store.path(Part::Inner, &replica::volume(p.generation), &p.snapshot),
        seed.clone(),
    );
    let mut root = seed;
    root["stateful"] = json!(false);
    root["profiles"] = json!([]);
    root["devices"] = json!({"root":{"type":"disk","path":"/","pool":"pool"}});
    fake.insert(&store.path(Part::Container, &name, &p.snapshot), root);
    Verified {
        generation: p.generation,
        identity: store
            .identity(
                &name,
                Some(&replica::volume(p.generation)),
                &p.snapshot,
                false,
            )
            .unwrap(),
    }
}

pub(in crate::executor::instance) fn check_task_copy(
    fake: &orbit_incus::fake::Fake,
    verified: &Verified,
) -> Result<(), ActionError> {
    check_copy_in(&stage_store(fake), &plan().snapshot, verified, true, 3)
}
