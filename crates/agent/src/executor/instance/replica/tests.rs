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
    let url = format!(
        "http://incus/1.0/storage-pools/inner/volumes/custom/{volume}/files?project={project}&path=/marker"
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
    let refresh = Some((InnerTransfer::ZfsRefresh, None));
    assert_eq!(
        store.prepare_inner(&p, &before, refresh).unwrap(),
        (name, None)
    );
}

#[test]
fn inner_fallback_rechecks_both_halves_before_cloning_the_seed() {
    let fake = orbit_incus::fake::Fake::new();
    let p = plan();
    let (store, before) = source_pair(&fake, &p);
    let mode = InnerTransfer::ZfsRefresh;
    store.stage_root(&p, &before, Some(mode)).unwrap();
    let offer = || store.prepare_inner(&p, &before, Some((mode, None)));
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
    assert_eq!(offer().unwrap(), (name.clone(), None));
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

#[test]
fn staged_inner_offer_rechecks_the_restored_stage_without_rebuilding_it() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let p = plan();
    let stage = Stage::new(&store, &p, Side::Source).unwrap();
    let mode = Some(InnerTransfer::ZfsRefresh);
    stage
        .copy_local(None, |body| {
            put_receive(&fake, body, &[("seed-1111111", 1), (&p.snapshot, 2)]);
            Ok(())
        })
        .unwrap();
    let (_, staged) = store.staged_inner(&p, mode).unwrap();
    assert!(fake.calls().iter().all(|c| c.body["migration"] != true));
    let before = fake.calls().len();
    assert_eq!(
        store.reopen_inner(&p, &staged).unwrap(),
        (stage.name.clone(), mode)
    );
    assert!(fake.calls()[before..].iter().all(|c| c.method == "GET"));

    let mut other = p.clone();
    other.generation = Uuid::new_v4();
    assert!(store.reopen_inner(&other, &staged).is_err());
    let path = volume_path(&stage.name);
    let mut meta = fake.doc(&path).unwrap();
    meta["config"]["user.orbit.replica_incomplete"] = json!("true");
    fake.insert(&path, meta.clone());
    assert!(store.reopen_inner(&p, &staged).is_err());
    meta["config"]
        .as_object_mut()
        .unwrap()
        .remove("user.orbit.replica_incomplete");
    fake.insert(&path, meta);
    let seed = store.path(Part::Inner, &stage.name, &p.snapshot);
    let mut retake = fake.doc(&seed).unwrap();
    retake["created_at"] = json!("2026-01-03T00:00:00Z");
    fake.insert(&seed, retake);
    assert!(store.reopen_inner(&p, &staged).is_err());
}

#[test]
fn inner_stage_prefers_only_a_present_earlier_seed_over_the_newest_predecessor() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let mut p = plan();
    p.snapshot = "seed-eeeeeee".into();
    let stage = Stage::new(&store, &p, Side::Source).unwrap();
    let oldest = "seed-aaaaaaa";
    let newest = "seed-ddddddd";
    for (hint, expected) in [
        (Some(oldest), oldest),
        (None, newest),
        (Some("seed-0000000"), newest),
        (Some(p.snapshot.as_str()), newest),
    ] {
        stage
            .copy_local(hint, |body| {
                put_receive(
                    &fake,
                    body,
                    &[
                        (oldest, 1),
                        ("seed-bbbbbbb", 2),
                        ("seed-ccccccc", 3),
                        (newest, 4),
                        (&p.snapshot, 5),
                    ],
                );
                Ok(())
            })
            .unwrap();
        let snapshots = store
            .local
            .volume_snapshot_list("nested", "pool", &stage.name, deadline(5))
            .unwrap();
        assert_eq!(snapshots, [expected, &p.snapshot], "hint {hint:?}");
    }
}

#[test]
fn source_restores_only_the_requested_seed_and_keeps_one_ancestor_on_retake() {
    let fake = orbit_incus::fake::Fake::new();
    let store = stage_store(&fake);
    let p = plan();
    let stage = Stage::new(&store, &p, Side::Source).unwrap();
    let mut other = p.clone();
    other.destination = "other".into();
    assert_ne!(
        stage.name,
        Stage::new(&store, &other, Side::Source).unwrap().name
    );
    let path = volume_path(&stage.name);
    let snapshots = || {
        store
            .local
            .volume_snapshot_list("nested", "pool", &stage.name, deadline(5))
            .unwrap()
    };
    for (refresh, hint) in [(false, "seed-2222222"), (true, "seed-invalid")] {
        stage
            .copy_local(Some(hint), |body| {
                assert_eq!(body["source"]["refresh"], refresh);
                assert_eq!(body["source"]["volume_only"], false);
                if refresh {
                    assert_eq!(snapshots(), ["seed-fffffff"]);
                    assert_eq!(
                        fake.doc(&path).unwrap()["config"]["user.orbit.replica_incomplete"],
                        "true"
                    );
                }
                put_receive(
                    &fake,
                    body,
                    &[
                        ("seed-1111111", 1),
                        ("seed-invalid", 1),
                        ("seed-fffffff", 2),
                        (&p.snapshot, 3),
                        ("seed-2222222", 4),
                        ("next-3333333", 5),
                        ("prev-4444444", 6),
                        ("other", 7),
                    ],
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(snapshots(), ["seed-abc1234", "seed-fffffff"]);
        assert!(
            fake.doc(&path).unwrap()["config"]
                .get("user.orbit.replica_incomplete")
                .is_none()
        );
    }
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| c.method == "PUT"
                && c.target == path
                && c.body == json!({"restore":p.snapshot}))
            .count(),
        2
    );
    let mut attempts = Vec::new();
    stage
        .copy_local(None, |body| {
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
        stage.copy_local(None, |_| Ok(())).is_err(),
        "missing requested seed must never be offered"
    );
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
            .receive(|_, body| {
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
    assert!(stage.receive(|_, _| Err(invalid())).is_err());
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
        .receive(|_, body| {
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
                .receive(|_, _| panic!("must refuse before receive"))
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
