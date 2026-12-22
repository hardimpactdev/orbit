//! The fail-closed classification of a peer on the host socket.

#![expect(clippy::panic, reason = "test helpers panic as assertions")]

use super::*;
use crate::ipc::{CEF_HOST_SIGNING_ID, IpcServer, PeerRejection, PeerRequirement};
use conn_web_proto::Hello;
use std::cell::RefCell;
use std::fs::File;
use std::io::Write as _;

fn hash(byte: u8) -> Option<Vec<u8>> {
    Some(vec![byte; 20])
}

fn facts() -> DevFacts {
    DevFacts {
        pid: 42,
        running: Some(PathBuf::from(
            "/stage/Commander CEF Host.app/Contents/MacOS/conn-cef-host",
        )),
        allowed: vec![
            PathBuf::from("/stage/Commander CEF Host.app/Contents/MacOS/conn-cef-host"),
            PathBuf::from("/bundle/Commander CEF Host.app/Contents/MacOS/conn-cef-host"),
        ],
        profile: Ok(()),
        peer_cdhash: hash(1),
        expected_cdhash: hash(1),
        staged_fresh: Some(Ok(true)),
    }
}

#[test]
fn a_development_peer_matches_only_with_every_proof() {
    assert_eq!(facts().verdict(), Ok(DevVerdict::Match));
    let unbundled = DevFacts {
        staged_fresh: None,
        ..facts()
    };
    assert_eq!(unbundled.verdict(), Ok(DevVerdict::Match));
}

#[test]
fn a_development_peer_at_any_other_path_is_refused() {
    for running in [
        None,
        Some(PathBuf::from("/tmp/conn-cef-host")),
        // A prefix or a sibling of the staged executable is not it.
        Some(PathBuf::from(
            "/stage/Commander CEF Host.app/Contents/MacOS",
        )),
        Some(PathBuf::from(
            "/stage/Commander CEF Host.app/Contents/MacOS/conn-cef-host2",
        )),
    ] {
        let refused = DevFacts {
            running: running.clone(),
            ..facts()
        };
        assert!(refused.verdict().is_err(), "{running:?} is refused");
    }
}

#[test]
fn a_development_peer_without_the_profile_lock_is_refused() {
    let refused = DevFacts {
        profile: Err(ProfileError::Invalid("held by process 7, not 42".into())),
        ..facts()
    };
    let why = refused.verdict().expect_err("refused");
    assert!(why.contains("profile"), "{why}");
}

#[test]
fn a_missing_code_directory_hash_fails_closed_and_never_matches() {
    for (peer, expected) in [(None, hash(1)), (hash(1), None), (None, None)] {
        let refused = DevFacts {
            peer_cdhash: peer.clone(),
            expected_cdhash: expected.clone(),
            ..facts()
        };
        let why = refused.verdict().expect_err("fail closed");
        assert!(why.contains("unknown"), "{peer:?} {expected:?}: {why}");
    }
}

#[test]
fn another_build_or_a_stale_staged_copy_is_a_mismatch() {
    let other = DevFacts {
        expected_cdhash: hash(2),
        ..facts()
    };
    assert!(matches!(other.verdict(), Ok(DevVerdict::Mismatch(_))));
    let stale = DevFacts {
        staged_fresh: Some(Ok(false)),
        ..facts()
    };
    assert_eq!(
        stale.verdict(),
        Ok(DevVerdict::Mismatch("the staged CEF host is stale"))
    );
    let unknown = DevFacts {
        staged_fresh: Some(Err("unreadable".into())),
        ..facts()
    };
    assert!(
        unknown.verdict().is_err(),
        "an unknown staged copy fails closed"
    );
}

/// Holds `conn-app.lock` in `profile` the way the host does, with `pid` written in it.
fn hold_profile(profile: &Path, pid: u32) -> File {
    std::fs::create_dir_all(profile).expect("profile");
    let mut file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(profile.join("conn-app.lock"))
        .expect("lock file");
    file.try_lock().expect("lock");
    write!(file, "{pid}").expect("pid");
    file
}

#[test]
fn gathered_facts_of_this_very_process_match() {
    let root = tempfile::tempdir().expect("tempdir");
    let exe = std::env::current_exe().expect("exe");
    let command = HostCommand::development(exe.clone());
    let options = HostOptions::new(root.path().join("ns"), root.path().join("profile"));
    let _held = hold_profile(&options.profile_dir, std::process::id());
    let peer = ipc::PeerIdentity {
        pid: i32::try_from(std::process::id()).expect("pid"),
        uid: ipc::own_euid(),
        signing_identifier: None,
        cdhash: ipc::executable_cdhash(&exe),
    };
    let facts = DevFacts::gather(&command, &options, &peer);
    assert!(facts.peer_cdhash.is_some(), "the test binary is signed");
    assert_eq!(facts.verdict(), Ok(DevVerdict::Match), "{facts:?}");
    // The same process without the profile is refused.
    let elsewhere = HostOptions::new(root.path().join("ns"), root.path().join("other"));
    let facts = DevFacts::gather(&command, &elsewhere, &peer);
    assert!(facts.verdict().is_err());
    // As is one whose hash nobody reported.
    let unsigned = ipc::PeerIdentity {
        cdhash: None,
        ..peer
    };
    let facts = DevFacts::gather(&command, &options, &unsigned);
    assert!(facts.verdict().is_err());
}

/// A Release command whose verified host build has the code directory hash `cdhash` and whose
/// `HELLO` carries the archive digest `archive`.
fn release_command_of(cdhash: &str, archive: char) -> HostCommand {
    HostCommand::new(
        PathBuf::from("/Applications/Commander.app/Contents/Helpers/x"),
        Hello::new(archive.to_string().repeat(64), "release"),
        PeerRequirement::developer_id_pinned(CEF_HOST_SIGNING_ID, cdhash),
        AppChannel::Release,
    )
}

fn release_command() -> HostCommand {
    release_command_of(&"ab".repeat(20), 'a')
}

fn rejected() -> IpcError {
    IpcError::PeerRejected(PeerRejection::Requirement(-67050))
}

#[test]
fn a_release_command_pins_its_launch_and_not_its_attach() {
    let command = release_command();
    assert_eq!(
        *command.requirement(),
        PeerRequirement::developer_id_pinned(CEF_HOST_SIGNING_ID, &"ab".repeat(20)),
        "a freshly launched host must be exactly the verified build"
    );
    assert_eq!(
        *command.attach_requirement(),
        PeerRequirement::developer_id(CEF_HOST_SIGNING_ID),
        "a running host may be any build of Commander's Developer ID host"
    );
    // Development keeps one requirement for both.
    let dev = HostCommand::development(PathBuf::from("/tmp/conn-cef-host"));
    assert_eq!(dev.attach_requirement(), dev.requirement());
}

#[test]
fn a_release_peer_that_fails_the_attach_requirement_is_an_imposter() {
    let root = tempfile::tempdir().expect("tempdir");
    let command = release_command();
    let options = HostOptions::new(root.path().join("ns"), root.path().join("profile"));
    let tried = RefCell::new(Vec::new());
    let connect = |requirement: &PeerRequirement| {
        tried.borrow_mut().push(requirement.clone());
        Err(rejected())
    };
    let Err(err) = authenticate_with(&command, &options, None, &connect) else {
        panic!("an imposter must be refused");
    };
    assert!(matches!(err.error(), WebError::Integrity(_)), "{err}");
    assert_eq!(
        *tried.borrow(),
        vec![PeerRequirement::developer_id(CEF_HOST_SIGNING_ID)],
        "only Commander's Developer ID host requirement, never the pinned build"
    );
}

/// A host on `dir` that answers one client's `HELLO` with `hello` and keeps the connection until
/// the test ends; returns what the client's first frame was.
#[cfg(not(conn_web_official_release))]
fn serve_hello(
    server: IpcServer,
    hello: Hello,
) -> std::thread::JoinHandle<Result<ipc::FirstFrame, IpcError>> {
    std::thread::spawn(move || {
        let mut conn = server
            .accept_timeout(Duration::from_secs(5))
            .expect("accepted");
        let first = conn.accept_preamble(&hello, Duration::from_secs(5));
        // Hold the connection until the client lets go.
        conn.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let _ = conn.recv();
        first
    })
}

/// Connects through the real socket for the Release attach requirement only (a development
/// test build cannot prove a Developer ID signature), and rejects any other requirement.
#[cfg(not(conn_web_official_release))]
fn attach_only<'a>(
    dir: &'a Path,
    command: &'a HostCommand,
    tried: &'a RefCell<Vec<PeerRequirement>>,
) -> impl Fn(&PeerRequirement) -> Result<Connection, IpcError> + 'a {
    move |requirement: &PeerRequirement| {
        tried.borrow_mut().push(requirement.clone());
        if requirement == command.attach_requirement() {
            ipc::connect(dir, &PeerRequirement::SameUser)
        } else {
            Err(rejected())
        }
    }
}

#[cfg(not(conn_web_official_release))]
#[test]
fn a_release_host_of_another_cdhash_with_a_matching_hello_is_kept() {
    // Two Release builds of the same host: each stamps its own commit into the host bundle, so
    // their code directory hashes differ, and their frozen `HELLO` is the same.
    for cdhash in ["ab".repeat(20), "cd".repeat(20)] {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("ns");
        let command = release_command_of(&cdhash, 'a');
        let server = IpcServer::bind(&dir, PeerRequirement::SameUser).expect("bind");
        let host = serve_hello(server, release_command().hello().clone());
        let options = HostOptions::new(dir.clone(), root.path().join("profile"));
        let tried = RefCell::new(Vec::new());
        let connect = attach_only(&dir, &command, &tried);
        match probe_with(
            &command,
            &options,
            None,
            Instant::now() + options.contention_budget,
            &connect,
        ) {
            Ok(Probe::Attached(session)) => {
                assert!(session.is_attached());
                assert_eq!(session.pid(), std::process::id());
                drop(session);
            }
            Ok(Probe::Mismatch { why, .. }) => panic!("a matching HELLO is kept: {why}"),
            Ok(Probe::Busy(why)) => panic!("busy: {why}"),
            Ok(Probe::Absent) => panic!("the host is there"),
            Err(err) => panic!("not an imposter: {err}"),
        }
        assert_eq!(
            *tried.borrow(),
            vec![PeerRequirement::developer_id(CEF_HOST_SIGNING_ID)],
            "never the pinned build"
        );
        assert!(matches!(
            host.join().expect("host"),
            Ok(ipc::FirstFrame::Hello)
        ));
    }
}

#[cfg(not(conn_web_official_release))]
#[test]
fn a_release_host_with_another_hello_is_a_mismatch_to_replace() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("ns");
    // Same host code, another CEF archive: replaced, whatever its code directory hash.
    let command = release_command_of(&"ab".repeat(20), 'b');
    let server = IpcServer::bind(&dir, PeerRequirement::SameUser).expect("bind");
    let host = serve_hello(server, release_command().hello().clone());
    let options = HostOptions::new(dir.clone(), root.path().join("profile"));
    let tried = RefCell::new(Vec::new());
    let connect = attach_only(&dir, &command, &tried);
    match probe_with(
        &command,
        &options,
        None,
        Instant::now() + options.contention_budget,
        &connect,
    ) {
        Ok(Probe::Mismatch { pid, why }) => {
            assert_eq!(pid, i32::try_from(std::process::id()).expect("pid"));
            assert!(why.contains("HELLO"), "{why}");
        }
        Ok(Probe::Attached(_)) => panic!("another HELLO is never kept"),
        Ok(Probe::Busy(why)) => panic!("busy: {why}"),
        Ok(Probe::Absent) => panic!("the host is there"),
        Err(err) => panic!("not an imposter: {err}"),
    }
    assert!(matches!(
        host.join().expect("host"),
        Err(IpcError::Handshake(_))
    ));
}

#[cfg(not(conn_web_official_release))]
#[test]
fn a_release_imposter_is_refused_without_replaced_and_nobody_is_absent() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("ns");
    let server = listen(&dir);
    let command = release_command();
    let options = HostOptions::new(dir.clone(), root.path().join("profile"));
    // The peer answers but proves no Developer ID signature: an imposter.
    let imposter = |_: &PeerRequirement| {
        let conn = ipc::connect(&dir, &PeerRequirement::SameUser)?;
        drop(conn);
        Err(rejected())
    };
    let Err(err) = probe_with(
        &command,
        &options,
        None,
        Instant::now() + options.contention_budget,
        &imposter,
    ) else {
        panic!("an imposter must be refused");
    };
    assert!(matches!(err.error(), WebError::Integrity(_)), "{err}");
    assert_no_frame(&server);
    // Nobody there at all is absent, not an imposter.
    drop(server);
    let _ = std::fs::remove_file(dir.join(ipc::SOCKET_FILE));
    let absent = |requirement: &PeerRequirement| ipc::connect(&dir, requirement);
    assert!(matches!(
        authenticate_with(&command, &options, None, &absent),
        Ok(None)
    ));
}

#[test]
fn attach_notes_name_the_outcome_the_pid_and_why() {
    let note = |outcome| {
        AttachNote {
            call: AttachCall::ConnectExisting,
            outcome,
        }
        .to_string()
    };
    assert_eq!(
        note(AttachOutcome::Keep { pid: 7 }),
        "cef_host_attach call=connect_existing outcome=keep pid=7"
    );
    assert_eq!(
        note(AttachOutcome::Skip {
            pid: Some(7),
            why: "the CEF host speaks another HELLO (ArchiveMismatch)".into(),
        }),
        "cef_host_attach call=connect_existing outcome=skip pid=7 \
         why=\"the CEF host speaks another HELLO (ArchiveMismatch)\""
    );
    assert_eq!(
        note(AttachOutcome::Absent),
        "cef_host_attach call=connect_existing outcome=absent"
    );
    let replace = AttachNote {
        call: AttachCall::ConnectOrStart,
        outcome: AttachOutcome::Replace {
            pid: 9,
            why: "x".into(),
        },
    };
    assert_eq!(
        replace.to_string(),
        "cef_host_attach call=connect_or_start outcome=replace pid=9 why=\"x\""
    );
}

#[cfg(not(conn_web_official_release))]
#[test]
fn a_development_peer_that_is_not_the_host_is_refused_and_never_replaced() {
    // This test process serves the socket: it is not the command's executable.
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("ns");
    let server = IpcServer::bind(&dir, PeerRequirement::SameUser).expect("bind");
    let command = HostCommand::development(root.path().join("conn-cef-host"));
    let options = HostOptions::new(dir, root.path().join("profile"));
    let accept = std::thread::spawn(move || {
        // Whatever the client does, it must never send a first frame.
        let conn = server.accept_timeout(Duration::from_secs(5));
        let mut conn = conn.expect("accepted");
        conn.set_read_timeout(Some(Duration::from_millis(500)))
            .expect("timeout");
        conn.recv().err()
    });
    let Err(err) = authenticate(&command, &options, None) else {
        panic!("refused");
    };
    assert!(matches!(err.error(), WebError::Integrity(_)), "{err}");
    let read = accept.join().expect("accept");
    assert!(
        matches!(read, Some(IpcError::Disconnected)),
        "the client closed without a frame (no `Replaced`): {read:?}"
    );
}

#[cfg(not(conn_web_official_release))]
#[test]
fn a_leaving_host_that_fails_a_proof_is_absent_and_anyone_else_an_imposter() {
    // This test process serves the socket: not the command's executable, and no profile.
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("ns");
    let server = IpcServer::bind(&dir, PeerRequirement::SameUser).expect("bind");
    let command = HostCommand::development(root.path().join("conn-cef-host"));
    let options = HostOptions::new(dir, root.path().join("profile"));
    let own = i32::try_from(std::process::id()).expect("pid");
    assert!(
        matches!(authenticate(&command, &options, Some(own)), Ok(None)),
        "the host sent `Replaced`, letting go"
    );
    let Err(err) = authenticate(&command, &options, Some(own.wrapping_add(1))) else {
        panic!("another process is refused");
    };
    assert!(matches!(err.error(), WebError::Integrity(_)), "{err}");
    drop(server);
}

#[cfg(not(conn_web_official_release))]
fn listen(dir: &Path) -> std::os::unix::net::UnixListener {
    ipc::ensure_private_dir(dir).expect("private socket directory");
    std::os::unix::net::UnixListener::bind(dir.join(ipc::SOCKET_FILE)).expect("listen")
}

// A closed client may no longer have a LOCAL_PEERTOKEN. Inspect the bytes directly.
#[cfg(not(conn_web_official_release))]
fn assert_no_frame(server: &std::os::unix::net::UnixListener) {
    use std::io::Read as _;
    fn wait<T>(mut op: impl FnMut() -> std::io::Result<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match op() {
                Ok(value) => return value,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(err) => panic!("waiting for the client to disconnect: {err}"),
            }
        }
    }
    server.set_nonblocking(true).expect("nonblocking");
    let (mut stream, _) = wait(|| server.accept());
    stream.set_nonblocking(true).expect("nonblocking");
    assert_eq!(wait(|| stream.read(&mut [0])), 0, "no HELLO or Replaced");
}

#[cfg(not(conn_web_official_release))]
#[test]
fn a_departing_host_cannot_consume_a_new_budget_or_ignore_cancellation() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let root = tempfile::tempdir().expect("tempdir");
    let command = HostCommand::development(std::env::current_exe().expect("exe"));
    let mut options = HostOptions::new(root.path().join("ns"), root.path().join("profile"));
    let pid = std::process::id();
    let _profile = hold_profile(&options.profile_dir, pid);
    let _server = IpcServer::bind(&options.socket_dir, PeerRequirement::SameUser).expect("bind");
    options.departing = Some(super::super::DepartingHost {
        pid,
        start_time_us: None,
    });

    // Cancel after the probe's initial check, while it connects. The handshake
    // must propagate cancellation instead of reporting the departing peer as busy.
    let cancelled = Arc::new(AtomicBool::new(false));
    options.cancel = Some(Arc::clone(&cancelled));
    let connect = |requirement: &PeerRequirement| {
        let conn = ipc::connect(&options.socket_dir, requirement)?;
        cancelled.store(true, Ordering::Release);
        Ok(conn)
    };
    let deadline = Instant::now() + options.contention_budget;
    let Err(err) = probe_with(&command, &options, None, deadline, &connect) else {
        panic!("cancellation must end the probe");
    };
    assert!(err.to_string().contains("cancelled"), "{err}");

    // Leave the socket listening but silent. No server thread has to reply within
    // PROBE_POLL, and every unanswered HELLO must share the original budget.
    options.cancel = None;
    options.contention_budget = Duration::from_millis(200);
    let began = Instant::now();
    let err = connect_or_start(&command, &options, &mut |_| panic!("never running"))
        .expect_err("no successor");
    let elapsed = began.elapsed();
    assert!(elapsed >= options.contention_budget);
    assert!(elapsed < Duration::from_secs(2), "{err}");
    assert!(err.to_string().contains("could not be reached"), "{err}");
    assert!(err.to_string().contains("is exiting"), "{err}");
}

#[cfg(not(conn_web_official_release))]
#[test]
fn a_reused_pid_with_a_different_start_time_is_an_eligible_successor() {
    let root = tempfile::tempdir().expect("tempdir");
    let command = HostCommand::development(std::env::current_exe().expect("exe"));
    let mut options = HostOptions::new(root.path().join("ns"), root.path().join("profile"));
    let pid = std::process::id();
    let _profile = hold_profile(&options.profile_dir, pid);
    let server = IpcServer::bind(&options.socket_dir, PeerRequirement::SameUser).expect("bind");
    let host = serve_hello(server, command.hello.clone());
    let now = ipc::process_incarnation(pid).expect("current incarnation");
    options.departing = Some(super::super::DepartingHost {
        pid,
        start_time_us: Some(now.start_time_us - 1),
    });
    let session = connect_or_start(&command, &options, &mut |_| {}).expect("attach to successor");
    assert!(session.is_attached());
    assert_eq!(session.pid(), pid);
    drop(session);
    assert!(matches!(
        host.join().expect("host"),
        Ok(ipc::FirstFrame::Hello)
    ));
}

#[cfg(not(conn_web_official_release))]
#[test]
fn an_unheld_profile_retries_until_the_peer_holds_it() {
    let root = tempfile::tempdir().expect("tempdir");
    let command = HostCommand::development(std::env::current_exe().expect("exe"));
    let mut options = HostOptions::new(root.path().join("ns"), root.path().join("profile"));
    options.contention_budget = Duration::from_secs(5);
    let lock = ipc::HostLock::acquire(&options.socket_dir).expect("host lock");
    let first_listener = listen(lock.dir());
    let profile = hold_profile(&options.profile_dir, std::process::id());
    profile.unlock().expect("unheld");
    let hello = command.hello.clone();
    let holder = std::thread::spawn(move || {
        assert_no_frame(&first_listener);
        // Unlink our socket under host.lock, as IpcServer does on drop. Keep the
        // listener open through the rebind so the test cannot rely on its last fd closing.
        std::fs::remove_file(lock.dir().join(ipc::SOCKET_FILE)).expect("unlink first listener");
        profile.lock().expect("take profile after the first probe");
        let server = IpcServer::bind_with_lock(&lock, PeerRequirement::SameUser).expect("bind");
        drop(first_listener);
        let mut conn = server
            .accept_timeout(Duration::from_secs(5))
            .expect("retry");
        assert!(matches!(
            conn.accept_preamble(&hello, Duration::from_secs(2)),
            Ok(ipc::FirstFrame::Hello)
        ));
        (server, profile, conn, lock)
    });
    let session = connect_or_start(&command, &options, &mut |_| {}).expect("attached on retry");
    assert!(session.is_attached());
    assert_eq!(session.pid(), std::process::id());
    let _holder = holder.join().expect("holder");
}

#[cfg(not(conn_web_official_release))]
#[test]
fn an_unheld_profile_times_out_and_never_authorizes_replacement() {
    let root = tempfile::tempdir().expect("tempdir");
    let command = HostCommand::development(std::env::current_exe().expect("exe"));
    let mut options = HostOptions::new(root.path().join("ns"), root.path().join("profile"));
    let server = listen(&options.socket_dir);
    let profile = hold_profile(&options.profile_dir, std::process::id());
    profile.unlock().expect("unheld");
    options.contention_budget = Duration::ZERO;
    let err = connect_or_start(&command, &options, &mut |_| {}).expect_err("budget exhausted");
    assert!(matches!(err.error(), WebError::Runtime(_)), "{err}");
    assert_eq!(err.pid(), None);
    assert_no_frame(&server);
    let pid = i32::try_from(std::process::id()).expect("pid");
    assert!(matches!(
        reboot(&command, &options, pid, Instant::now()),
        Ok(Reboot::Busy(_))
    ));
    assert_no_frame(&server);
}

#[cfg(not(conn_web_official_release))]
#[test]
fn only_a_verified_holder_can_be_a_build_mismatch() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("ns");
    let server = listen(&dir);
    let authenticate = |facts: DevFacts| {
        let conn = ipc::connect(&dir, &PeerRequirement::SameUser).expect("connect");
        facts.authenticate(conn, None)
    };
    let unheld = || DevFacts {
        profile: Err(ProfileError::Unheld("conn-app.lock".into())),
        ..facts()
    };
    for refused in [
        DevFacts {
            running: Some("/wrong".into()),
            ..unheld()
        },
        DevFacts {
            peer_cdhash: None,
            ..unheld()
        },
        DevFacts {
            expected_cdhash: None,
            ..unheld()
        },
        DevFacts {
            expected_cdhash: hash(2),
            ..unheld()
        },
        DevFacts {
            profile: Err(ProfileError::Invalid("another pid".into())),
            ..facts()
        },
    ] {
        let Err(err) = authenticate(refused) else {
            panic!("must fail closed")
        };
        assert!(matches!(err.error(), WebError::Integrity(_)), "{err}");
        assert_no_frame(&server);
    }
    assert!(matches!(
        authenticate(DevFacts {
            expected_cdhash: hash(2),
            ..facts()
        }),
        Ok(Some(Auth::Mismatch(..)))
    ));
}
