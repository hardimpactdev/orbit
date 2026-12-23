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

#[test]
fn host_remote_control_setup_update_restart_and_opt_out_preserve_factory() {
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
    let off = Desired::parse("mini", &json!({"settings":{"remote_control":false}})).unwrap();
    restart
        .apply(Some(off), None, |_| panic!("off"), execute)
        .unwrap();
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
fn host_remote_control_losing_persisted_identity_deactivates_the_link() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = Supervisor::new(dir.path(), "mini", Arc::default());
    let apply = |order| {
        supervisor.apply(
            order,
            Some(501),
            |_| Some((dir.path().to_owned(), "v1".into())),
            |_, _| Ok(()),
        )
    };
    apply(Some(enabled())).unwrap();
    assert!(supervisor.active.borrow().is_some());
    supervisor.report(Some(Status::Ready));
    fs::remove_file(&supervisor.path).unwrap();
    apply(None).unwrap();
    assert!(supervisor.active.borrow().is_none());
    assert_eq!(supervisor.digest(), None);
    assert_eq!(supervisor.status(), Some(Status::NotRunning));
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
    let supervisor = Supervisor::default();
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
