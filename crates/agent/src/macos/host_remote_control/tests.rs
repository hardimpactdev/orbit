use super::super::vmpal;
use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;

fn enabled() -> Desired {
    Desired::parse("mini", &json!({
        "settings":{"remote_control":true},
        "host_identity":{"target":{"node":"mini","wireguard_ip":"10.44.0.9","wireguard_network":"10.44.0.0/24"},"hub_key":([7u8;32])}
    })).unwrap()
}

#[tokio::test]
async fn devices_disabling_agents_keeps_the_active_screen_link_and_release() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new(dir.path(), "mini", Arc::default());
    let mut params = json!({
        "settings": {"remote_control":true, "devices":true, "devices_allow_agents":true},
        "host_identity": enabled().identity,
        "device_setup": {"tools":orbit_proto::tool_pins::device_tools(), "hub_public_key":([7u8;32])},
    });
    let release = |_| Some((dir.path().to_owned(), "v1".into()));
    let first = Desired::parse("mini", &params).unwrap();
    supervisor
        .apply(Some(first.clone()), Some(501), release, |uid, job| {
            assert_eq!(uid, 501);
            assert!(matches!(job, Job::Install { .. }));
            Ok(())
        })
        .unwrap();
    let link = supervisor.active.subscribe();
    let active = link.borrow().clone().unwrap();
    let mut status = supervisor.status.subscribe();
    let (server, mut app) = UnixStream::pair().unwrap();
    let viewer = async {
        assert!(matches!(
            host_link::read(&mut app).await.unwrap(),
            Command::Activate { .. }
        ));
        host_link::write(&mut app, &Status::Ready).await.unwrap();
        status.changed().await.unwrap();
        assert_eq!(supervisor.status(), Some(Status::Ready));

        params["settings"]["devices_allow_agents"] = json!(false);
        let next = Desired::parse("mini", &params).unwrap();
        assert_ne!(first.digest, next.digest);
        supervisor
            .apply(Some(next.clone()), Some(501), release, |_, _| {
                panic!("device policy must not restart Screen")
            })
            .unwrap();
        // serve cancels the viewer on any active notification, even a transient reset.
        assert!(!link.has_changed().unwrap());
        assert!(!status.has_changed().unwrap());
        assert_eq!(supervisor.digest().as_deref(), Some(next.digest.as_str()));
        let saved: Saved = serde_json::from_slice(&fs::read(&supervisor.path).unwrap()).unwrap();
        assert_eq!(saved.desired, next);
        assert_eq!(saved.installed.as_deref(), Some("v1"));
        assert_eq!(saved.owner, Some(501));

        host_link::write(&mut app, &Status::NeedsPermissions)
            .await
            .unwrap();
        status.changed().await.unwrap();
        assert_eq!(supervisor.status(), Some(Status::NeedsPermissions));
    };
    tokio::select! {
        () = viewer => {}
        _ = supervisor.session(server, active) => panic!("premature disconnect"),
    }
}

#[test]
fn host_remote_control_rotating_the_hub_key_replaces_the_link_on_the_same_release() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new(dir.path(), "mini", Arc::default());
    let release = |_| Some((dir.path().to_owned(), "v1".into()));
    let mut order = enabled();
    supervisor
        .apply(Some(order.clone()), Some(501), release, |_, _| Ok(()))
        .unwrap();
    let link = supervisor.active.subscribe();
    order.identity.as_mut().unwrap().hub_key = [8; 32];
    let mut installed = false;
    supervisor
        .apply(Some(order), Some(501), release, |_, job| {
            assert!(matches!(job, Job::Install { identity, .. } if identity.hub_key == [8; 32]));
            installed = true;
            Ok(())
        })
        .unwrap();
    assert!(installed);
    assert!(link.has_changed().unwrap());
    assert_eq!(link.borrow().as_ref().unwrap().identity.hub_key, [8; 32]);
}

#[test]
fn host_remote_control_setup_update_restart_and_opt_out_preserve_factory() {
    check_host_install_and_cleanup(false);
}

#[test]
fn host_remote_control_losing_persisted_identity_deactivates_the_link() {
    check_host_install_and_cleanup(true);
}

fn check_host_install_and_cleanup(lose_setup: bool) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("user");
    let agents = home.join("Library/LaunchAgents");
    let bundle = dir.path().join("Orbit Remote Control.app");
    fs::create_dir_all(&agents).unwrap();
    fs::create_dir(&bundle).unwrap();
    let labels = [
        "dev.hardimpact.orbit.remote-control",
        "dev.hardimpact.orbit.remote-control.helper",
    ];
    let factory = agents.join("com.nckrtl.conn-screen.plist");
    fs::write(&factory, "factory").unwrap();
    let create = || Supervisor::new(dir.path(), "mini", Arc::default());
    let supervisor = create();
    assert!(Desired::parse("mini", &json!({"settings":{"remote_control":true}})).is_err());
    supervisor
        .apply(
            Some(enabled()),
            Some(501),
            |_| None,
            |_, _| panic!("missing release"),
        )
        .unwrap();
    assert_eq!(supervisor.status(), Some(Status::NotRunning));
    let calls = std::cell::RefCell::new(Vec::new());
    let execute = |uid, job: &Job| {
        assert_eq!(uid, 501);
        job.apply(&home, uid, |tool, args| {
            if args[0] == "install" {
                assert_eq!(tool, bundle.join("Contents/MacOS/orbit-remote-control"));
                assert_eq!(args, ["install", "--host"]);
                for label in labels {
                    fs::write(agents.join(format!("{label}.plist")), "loaded")?;
                }
            } else {
                assert_eq!(tool, Path::new("/bin/launchctl"));
                assert_eq!(args[0], "bootout");
            }
            calls.borrow_mut().push(args.join(" "));
            Ok(())
        })
    };
    for version in ["first", "first", "update"] {
        supervisor
            .apply(
                None,
                Some(501),
                |_| Some((bundle.clone(), version.into())),
                execute,
            )
            .unwrap();
    }
    assert_eq!(
        calls.borrow().as_slice(),
        ["install --host", "install --host"]
    );
    let node = home.join(".orbit/remote-control/node.json");
    let key = node.with_file_name("hub.pub");
    for path in [&node, &key] {
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(
        fs::read_to_string(&key).unwrap(),
        URL_SAFE_NO_PAD.encode([7; 32])
    );
    assert_eq!(
        serde_json::from_slice::<host_link::Node>(&fs::read(&node).unwrap()).unwrap(),
        enabled().identity.unwrap().target
    );
    let restart = create();
    restart
        .apply(
            None,
            Some(501),
            |_| Some((bundle.clone(), "update".into())),
            |_, _| panic!("restart must not bounce app"),
        )
        .unwrap();
    assert_eq!(restart.digest(), Some(enabled().digest));
    assert_eq!(restart.active.borrow().as_ref().unwrap().uid, 501);
    if lose_setup {
        restart.report(Some(Status::Ready));
        fs::remove_file(&restart.path).unwrap();
        restart
            .apply(None, Some(501), |_| panic!("no setup"), execute)
            .unwrap();
        assert!(restart.active.borrow().is_none());
        assert_eq!(restart.digest(), None);
        assert_eq!(restart.status(), Some(Status::NotRunning));
    }
    let off = Desired::parse("mini", &json!({"settings":{"remote_control":false}})).unwrap();
    // With intact state the Technician can clean up even after logout.
    let console = lose_setup.then_some(501);
    restart
        .apply(Some(off.clone()), console, |_| panic!("off"), execute)
        .unwrap();
    assert_eq!(restart.digest(), Some(off.digest));
    assert!(restart.active.borrow().is_none());
    assert!(!node.exists());
    for label in labels {
        assert!(!agents.join(format!("{label}.plist")).exists());
        assert!(calls.borrow().contains(&format!("bootout gui/501/{label}")));
    }
    assert_eq!(calls.borrow().len(), 4);
    assert_eq!(fs::read_to_string(factory).unwrap(), "factory");
    assert!(bundle.exists());
    assert!(!home.join(".conn").exists());
}

#[test]
fn host_remote_control_pending_opt_out_survives_logout_and_cleanup_failure() {
    let dir = tempfile::tempdir().unwrap();
    let create = || Supervisor::new(dir.path(), "mini", Arc::default());
    let off = Desired::parse("mini", &json!({"settings":{"remote_control":false}})).unwrap();
    let supervisor = create();
    assert!(
        supervisor
            .apply(
                Some(off.clone()),
                None,
                |_| panic!("off"),
                |_, _| panic!("no user")
            )
            .is_err()
    );
    assert_eq!(supervisor.digest(), None);
    let restart = create();
    assert!(
        restart
            .apply(
                None,
                Some(501),
                |_| panic!("off"),
                |uid, job| {
                    assert_eq!(uid, 501);
                    assert!(matches!(job, Job::Remove));
                    Err(io::ErrorKind::PermissionDenied.into())
                }
            )
            .is_err()
    );
    assert_eq!(restart.digest(), None);
    let retry = create();
    let mut cleaned = false;
    retry
        .apply(
            None,
            None,
            |_| panic!("off"),
            |uid, job| {
                assert_eq!(uid, 501);
                assert!(matches!(job, Job::Remove));
                cleaned = true;
                Ok(())
            },
        )
        .unwrap();
    assert!(cleaned);
    assert_eq!(retry.digest(), Some(off.digest));
}

#[test]
fn host_remote_control_requires_console_uid_and_remote_control_signature() {
    assert!(!authorized(501, None, Some(501), || true));
    assert!(!authorized(501, Some(501), None, || true));
    assert!(!authorized(501, Some(501), Some(502), || true));
    assert!(!authorized(501, Some(501), Some(501), || false));
    assert!(authorized(501, Some(501), Some(501), || true));
}

#[tokio::test(start_paused = true)]
async fn host_remote_control_readiness_and_only_unscoped_revocations_cross_the_link() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new(dir.path(), "mini", Arc::default());
    let routes = vmpal::Routes::new(Box::new(|_| Err("no routes".into())));
    let peer = "10.44.0.10";
    let drop_order = |params| {
        vmpal::drop_peer_with_host(&routes, &params, |ip| supervisor.drop_peer(ip)).unwrap()
    };
    let active = Active {
        uid: 501,
        identity: enabled().identity.unwrap(),
    };
    let (server, mut app) = UnixStream::pair().unwrap();
    let driver = async {
        assert!(
            matches!(host_link::read(&mut app).await.unwrap(), Command::Activate{identity} if identity == active.identity)
        );
        for status in [Status::Ready, Status::NeedsPermissions, Status::NotRunning] {
            host_link::write(&mut app, &status).await.unwrap();
            supervisor.changed.notified().await;
            assert_eq!(supervisor.status(), Some(status));
        }
        drop_order(json!({"peer_ip":peer,"instance_id":7}));
        assert!(supervisor.refusals.borrow().is_empty());
        drop_order(json!({"peer_ip":peer}));
        assert!(
            matches!(host_link::read(&mut app).await.unwrap(), Command::DropPeer{peer_ip,remaining_ms:70000..=70001} if peer_ip.to_string()==peer)
        );
    };
    tokio::select! {
        () = driver => {}
        _ = supervisor.session(server, active.clone()) => panic!("premature disconnect"),
    }
    time::advance(Duration::from_secs(10)).await;
    let (server, mut app) = UnixStream::pair().unwrap();
    tokio::select! {
        () = async {
            assert!(matches!(host_link::read(&mut app).await.unwrap(), Command::DropPeer{remaining_ms:60000..=60001,..}));
            assert!(matches!(host_link::read(&mut app).await.unwrap(), Command::Activate{..}));
        } => {}
        _ = supervisor.session(server, active) => panic!("premature disconnect"),
    }
}

#[tokio::test(start_paused = true)]
async fn host_remote_control_restart_replays_offline_drop_before_first_activation() {
    let dir = tempfile::tempdir().unwrap();
    let create = || Supervisor::new(dir.path(), "mini", Arc::default());
    let routes = vmpal::Routes::new(Box::new(|_| Err("no routes".into())));
    let peer = "10.44.0.10";
    let supervisor = create();
    vmpal::drop_peer_with_host(&routes, &json!({"peer_ip":peer}), |ip| {
        supervisor.drop_peer(ip)
    })
    .unwrap();
    let file = &supervisor.refusal_path;
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let saved: HashMap<Ipv4Addr, SystemTime> =
        serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    let until = saved[&peer.parse::<Ipv4Addr>().unwrap()];
    drop(supervisor);

    let restart = create();
    let before = SystemTime::now();
    restart
        .apply(
            Some(enabled()),
            Some(501),
            |_| Some((dir.path().to_owned(), "v1".into())),
            |_, _| Ok(()),
        )
        .unwrap();
    let active = restart.active.borrow().clone().unwrap();
    let after = SystemTime::now();
    let (server, mut app) = UnixStream::pair().unwrap();
    tokio::select! {
        () = async {
            let Command::DropPeer { peer_ip, remaining_ms } = host_link::read(&mut app).await.unwrap() else {
                panic!("activated before replaying refusal");
            };
            assert_eq!(peer_ip.to_string(), peer);
            let remaining = Duration::from_millis(remaining_ms);
            assert!(remaining >= until.duration_since(after).unwrap());
            assert!(remaining <= until.duration_since(before).unwrap() + Duration::from_millis(1));
            assert!(matches!(host_link::read(&mut app).await.unwrap(), Command::Activate{..}));
        } => {}
        _ = restart.session(server, active) => panic!("premature disconnect"),
    }
}

#[test]
fn host_remote_control_restore_rejects_corruption_and_skips_expired_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new(dir.path(), "mini", Arc::default());
    let path = &supervisor.refusal_path;
    let apply = |order| {
        supervisor.apply(
            order,
            Some(501),
            |_| Some((dir.path().to_owned(), "v1".into())),
            |_, _| Ok(()),
        )
    };
    fs::write(path, b"{").unwrap();
    assert!(apply(Some(enabled())).is_err());
    assert!(supervisor.active.borrow().is_none());
    assert!(supervisor.drop_peer("10.44.0.4".parse().unwrap()).is_err());
    assert_eq!(fs::read(path).unwrap(), b"{");
    let expired = json!({"10.44.0.10": SystemTime::UNIX_EPOCH});
    fs::write(path, serde_json::to_vec(&expired).unwrap()).unwrap();
    apply(None).unwrap();
    assert!(supervisor.active.borrow().is_some());
    assert!(supervisor.refusals.borrow().is_empty());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn host_remote_control_refuses_a_real_same_uid_test_process() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let _client = UnixStream::connect(&path).await.unwrap();
    let (stream, _) = listener.accept().await.unwrap();
    assert!(!signature::signed(&stream, "TEAMID1234"));
}
