use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::*;

// A concurrent fork can inherit a fixture's write descriptor and cause ETXTBSY on exec.
static FIXTURE_LOCK: Mutex<()> = Mutex::new(());

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "orbit-ufw-shim-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Fake `ufw` storing added rules in `dir/rules` and recording every invocation in `dir/calls`.
/// Creating `dir/inactive` makes `status` report `Status: inactive`.
fn fake_ufw(dir: &Path) -> String {
    let path = dir.join("ufw");
    let script = format!(
        r#"#!/bin/sh
set -eu
DIR="{dir}"
printf '%s\n' "$*" >> "$DIR/calls"
if [ "$1" = "status" ]; then
    if [ -f "$DIR/status-error" ]; then exit 4; fi
    if [ -f "$DIR/status-unknown" ]; then printf 'unrecognized status\n'; exit 0; fi
    if [ -f "$DIR/inactive" ]; then
        printf 'Status: inactive\n'
    else
        printf 'Status: active\n'
    fi
    exit 0
fi
if [ "$1" = "show" ] && [ "$2" = "added" ]; then
    printf 'Added user rules (see '\''ufw status'\'' for running firewall):\n'
    if [ -f "$DIR/rules" ]; then
        cat "$DIR/rules"
    fi
    exit 0
fi
if [ "$1" = "--force" ]; then
    shift
    # Expect either `delete allow ... comment <c>` or `route delete allow ... comment <c>`.
    comment=""
    prev=""
    for arg in "$@"; do
        if [ "$prev" = "comment" ]; then
            comment="$arg"
        fi
        prev="$arg"
    done
    if [ -f "$DIR/rules" ]; then
        grep -Fv " comment '$comment'" "$DIR/rules" > "$DIR/rules.new" || true
        mv "$DIR/rules.new" "$DIR/rules"
    fi
    exit 0
fi
line="ufw"
prev=""
for arg in "$@"; do
    if [ "$prev" = "comment" ]; then
        line="$line '$arg'"
    else
        line="$line $arg"
    fi
    prev="$arg"
done
printf '%s\n' "$line" >> "$DIR/rules"
"#,
        dir = dir.display()
    );
    fs::write(&path, script).expect("write fake ufw");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod fake ufw");
    path.to_string_lossy().into_owned()
}

#[test]
fn ensures_exact_scoped_bridge_rules_and_is_idempotent() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let dir = temp_dir("ensure");
    let ufw = fake_ufw(&dir);
    fs::write(dir.join("rules"), "ufw allow 22/tcp comment 'host-ssh'\n").expect("seed");

    assert!(status(&ufw).unwrap());
    assert!(bridge_rules(&ufw, "orbitaltinst0", "orbit", Change::Ensure).unwrap());

    let rules = fs::read_to_string(dir.join("rules")).expect("read rules");
    let lines: Vec<&str> = rules.lines().collect();
    assert_eq!(
        lines,
        [
            "ufw allow 22/tcp comment 'host-ssh'",
            "ufw allow in on orbitaltinst0 comment 'orbitaltinst0-in'",
            "ufw route allow in on orbitaltinst0 out on docker0 comment 'orbitaltinst0-docker'",
            "ufw route allow in on orbitaltinst0 out on orbit comment 'orbitaltinst0-wireguard'",
        ]
    );
    assert!(
        !rules.contains("to any"),
        "coexistence rules must never open `to any`"
    );

    // Repeating is a no-op.
    assert!(!bridge_rules(&ufw, "orbitaltinst0", "orbit", Change::Ensure).unwrap());

    // Removal deletes only our rules, using `route delete` for the route rules.
    assert!(bridge_rules(&ufw, "orbitaltinst0", "orbit", Change::Remove).unwrap());
    assert_eq!(
        fs::read_to_string(dir.join("rules")).expect("read after remove"),
        "ufw allow 22/tcp comment 'host-ssh'\n"
    );
    let calls = fs::read_to_string(dir.join("calls")).expect("read calls");
    assert!(calls.contains("--force delete allow in on orbitaltinst0 comment orbitaltinst0-in"));
    assert!(calls.contains(
        "--force route delete allow in on orbitaltinst0 out on docker0 comment orbitaltinst0-docker"
    ));
    assert!(!bridge_rules(&ufw, "orbitaltinst0", "orbit", Change::Remove).unwrap());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn inactive_or_missing_ufw_is_a_clean_noop() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let dir = temp_dir("inactive");
    let ufw = fake_ufw(&dir);
    fs::write(dir.join("inactive"), b"").expect("mark inactive");

    assert!(!status(&ufw).unwrap());
    assert!(!bridge_rules(&ufw, "orbitinst0", "orbit", Change::Ensure).unwrap());
    assert!(!dir.join("rules").exists());

    assert!(!status("/nonexistent/ufw-binary").unwrap());
    assert!(
        !bridge_rules(
            "/nonexistent/ufw-binary",
            "orbitinst0",
            "orbit",
            Change::Ensure
        )
        .unwrap()
    );
    assert!(
        !bridge_rules(
            "/nonexistent/ufw-binary",
            "orbitinst0",
            "orbit",
            Change::Remove
        )
        .unwrap()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_invalid_bridge_names() {
    for bad in ["", "bad name", "way-too-long-bridge-name", "br-*", "a/b"] {
        assert!(
            bridge_rules("/nonexistent/ufw", bad, "orbit", Change::Ensure).is_err(),
            "{bad}"
        );
        assert!(
            bridge_rules("/nonexistent/ufw", bad, "orbit", Change::Remove).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn failed_or_unrecognized_status_leaves_bridge_rules_untouched() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let dir = temp_dir("error");
    let ufw = fake_ufw(&dir);
    for (marker, expected) in [
        ("status-error", "ufw exited with exit status: 4"),
        ("status-unknown", "unrecognized ufw status"),
    ] {
        let marker = dir.join(marker);
        fs::write(&marker, b"").unwrap();
        assert_eq!(status(&ufw).unwrap_err().to_string(), expected);
        let err = bridge_rules(&ufw, "orbitinst0", "orbit", Change::Ensure).unwrap_err();
        assert_eq!(err.to_string(), expected);
        fs::remove_file(marker).unwrap();
    }
    assert_eq!(
        fs::read_to_string(dir.join("calls")).unwrap(),
        "status\n".repeat(4)
    );
    assert!(!dir.join("rules").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cluster_lan_ufw_sync_manages_only_orbit_tagged_rules() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let dir = temp_dir("cluster-lan");
    let ufw = fake_ufw(&dir);
    fs::write(
        dir.join("rules"),
        concat!(
            "ufw allow 22/tcp comment 'host-ssh'\n",
            "ufw allow in on orbitinst0 comment 'orbitinst0-in'\n",
            "ufw allow in proto udp from 192.168.6.99 to any port 51820 comment 'other-cluster-lan:192.168.6.99:udp:51820'\n",
        ),
    )
    .expect("seed");

    let wg = ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, 40),
        protocol: ClusterLanProtocol::Udp,
        port: NonZeroU16::new(51820).unwrap(),
    };
    let caddy = ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, 20),
        protocol: ClusterLanProtocol::Tcp,
        port: NonZeroU16::new(8443).unwrap(),
    };
    let public = ClusterLanAllow {
        source: Ipv4Addr::new(203, 0, 113, 5),
        protocol: ClusterLanProtocol::Udp,
        port: NonZeroU16::new(51820).unwrap(),
    };

    let first = sync_cluster_lan_with(
        &ufw,
        "orbit",
        &[wg, caddy, public],
        ClusterLanStep::Replace,
        None,
        &Mutex::default(),
    )
    .unwrap();
    assert!(first.changed);
    assert_eq!(first.diagnostics, Vec::<String>::new());
    let rules = fs::read_to_string(dir.join("rules")).unwrap();
    assert!(rules.contains("ufw allow 22/tcp comment 'host-ssh'"));
    assert!(rules.contains("ufw allow in on orbitinst0 comment 'orbitinst0-in'"));
    assert!(rules.contains("comment 'other-cluster-lan:192.168.6.99:udp:51820'"));
    assert!(rules.contains(
        "ufw allow in proto udp from 192.168.6.40 to any port 51820 comment 'orbit-cluster-lan:192.168.6.40:udp:51820'"
    ));
    assert!(rules.contains(
        "ufw allow in proto tcp from 192.168.6.20 to any port 8443 comment 'orbit-cluster-lan:192.168.6.20:tcp:8443'"
    ));
    assert!(!rules.contains("203.0.113.5"));

    // Repeating is a no-op.
    assert!(
        !sync_cluster_lan_with(
            &ufw,
            "orbit",
            &[wg, caddy],
            ClusterLanStep::Replace,
            None,
            &Mutex::default()
        )
        .unwrap()
        .changed
    );

    // Beside the former rules the new one is added, and those that are not asked for are named.
    let wg_new = ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, 41),
        ..wg
    };
    let text = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
    let change = Mutex::new(ClusterLanChange {
        confirmed: vec![caddy, wg],
        ..ClusterLanChange::default()
    });
    let step = |allows: &[ClusterLanAllow], step| {
        fs::remove_file(dir.join("calls")).unwrap();
        sync_cluster_lan_with(&ufw, "orbit", allows, step, None, &change).unwrap()
    };
    let before = text("rules");
    let added = step(&[wg_new], ClusterLanStep::Add);
    assert!(added.changed);
    assert_eq!(added.stale, [caddy, wg]);
    for kept in ["192.168.6.40", "8443", "192.168.6.41"] {
        assert!(text("rules").contains(kept), "{kept}: {}", text("rules"));
    }
    assert!(!text("calls").contains("delete"), "{}", text("calls"));
    // Those are deleted without another look, and so is everything taken back.
    assert!(step(&added.stale, ClusterLanStep::Delete).changed);
    assert!(!text("rules").contains("192.168.6.40") && !text("rules").contains("8443"));
    assert_eq!(text("calls").lines().count(), 2, "{}", text("calls"));
    assert!(step(&[], ClusterLanStep::Undo).changed);
    let sorted = |text: String| text.lines().map(str::to_owned).collect::<BTreeSet<_>>();
    assert_eq!(sorted(text("rules")), sorted(before));
    assert_eq!(text("calls").lines().count(), 3, "{}", text("calls"));

    // Replacing removes only stale orbit-cluster-lan rules and keeps unrelated rules intact.
    assert!(
        sync_cluster_lan_with(
            &ufw,
            "orbit",
            &[wg_new],
            ClusterLanStep::Replace,
            None,
            &Mutex::default()
        )
        .unwrap()
        .changed
    );
    let rules = fs::read_to_string(dir.join("rules")).unwrap();
    assert!(rules.contains("ufw allow 22/tcp comment 'host-ssh'"));
    assert!(rules.contains("comment 'other-cluster-lan:192.168.6.99:udp:51820'"));
    assert!(!rules.contains("192.168.6.40"));
    assert!(!rules.contains("8443"));
    assert!(rules.contains("192.168.6.41"));

    // Clearing removes the remaining orbit-cluster-lan rule only.
    assert!(
        sync_cluster_lan_with(
            &ufw,
            "orbit",
            &[],
            ClusterLanStep::Replace,
            None,
            &Mutex::default()
        )
        .unwrap()
        .changed
    );
    let rules = fs::read_to_string(dir.join("rules")).unwrap();
    assert!(!rules.contains("orbit-cluster-lan:"));
    assert!(rules.contains("ufw allow 22/tcp comment 'host-ssh'"));
    assert!(rules.contains("comment 'other-cluster-lan:192.168.6.99:udp:51820'"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cluster_lan_ufw_sync_preserves_matching_operator_allow_and_deny_rules() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let dir = temp_dir("cluster-lan-operator-rules");
    let ufw = fake_ufw(&dir);
    let op_allow = "ufw allow from 192.168.6.40 to any port 51820 proto udp comment 'ops-wg'";
    let op_deny = "ufw deny in proto tcp from 192.168.6.20 to any port 8443 comment 'ops-no-caddy'";
    let op_iface = "ufw allow in on eth0 proto udp from 192.168.6.41 to any port 51820 comment 'ops-eth0-only'";
    fs::write(
        dir.join("rules"),
        format!("{op_allow}\n{op_deny}\n{op_iface}\n"),
    )
    .expect("seed");

    let covered_by_allow = ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, 40),
        protocol: ClusterLanProtocol::Udp,
        port: NonZeroU16::new(51820).unwrap(),
    };
    let blocked_by_deny = ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, 20),
        protocol: ClusterLanProtocol::Tcp,
        port: NonZeroU16::new(8443).unwrap(),
    };
    let iface_scoped_peer = ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, 41),
        protocol: ClusterLanProtocol::Udp,
        port: NonZeroU16::new(51820).unwrap(),
    };
    let fresh_peer = ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, 42),
        protocol: ClusterLanProtocol::Udp,
        port: NonZeroU16::new(51820).unwrap(),
    };

    let sync = sync_cluster_lan_with(
        &ufw,
        "orbit",
        &[
            covered_by_allow,
            blocked_by_deny,
            iface_scoped_peer,
            fresh_peer,
        ],
        ClusterLanStep::Replace,
        None,
        &Mutex::default(),
    )
    .unwrap();
    assert!(sync.changed);
    assert_eq!(sync.diagnostics.len(), 1, "{:?}", sync.diagnostics);
    assert!(
        sync.diagnostics[0].contains("192.168.6.20")
            && sync.diagnostics[0].contains("8443/tcp")
            && sync.diagnostics[0].contains("deny"),
        "{:?}",
        sync.diagnostics
    );

    let rules = fs::read_to_string(dir.join("rules")).unwrap();
    let lines: Vec<&str> = rules.lines().collect();
    assert!(lines.contains(&op_allow), "{rules}");
    assert!(lines.contains(&op_deny), "{rules}");
    assert!(lines.contains(&op_iface), "{rules}");
    assert!(
        lines.contains(
            &"ufw allow in proto udp from 192.168.6.41 to any port 51820 comment 'orbit-cluster-lan:192.168.6.41:udp:51820'"
        ),
        "interface-scoped operator rule must not block adding Orbit's unscoped tagged rule: {rules}"
    );
    assert!(
        lines.contains(
            &"ufw allow in proto udp from 192.168.6.42 to any port 51820 comment 'orbit-cluster-lan:192.168.6.42:udp:51820'"
        ),
        "{rules}"
    );
    assert!(
        !rules.contains("orbit-cluster-lan:192.168.6.40:udp:51820"),
        "must not take over matching operator allow rule: {rules}"
    );
    assert!(
        !rules.contains("orbit-cluster-lan:192.168.6.20:tcp:8443"),
        "must not override matching operator deny rule: {rules}"
    );

    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    assert!(
        !calls.contains("192.168.6.40") && !calls.contains("192.168.6.20"),
        "ufw must never be called to modify or delete operator rules: {calls}"
    );

    // Cleanup removes only Orbit-tagged rules and leaves both operator allow and deny rules untouched.
    let cleanup = sync_cluster_lan_with(
        &ufw,
        "orbit",
        &[],
        ClusterLanStep::Replace,
        None,
        &Mutex::default(),
    )
    .unwrap();
    assert!(cleanup.changed);
    assert_eq!(cleanup.diagnostics, Vec::<String>::new());
    let rules = fs::read_to_string(dir.join("rules")).unwrap();
    assert_eq!(
        rules.lines().collect::<Vec<_>>(),
        vec![op_allow, op_deny, op_iface]
    );
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    assert!(
        !calls.contains("192.168.6.40") && !calls.contains("192.168.6.20"),
        "cleanup must never delete operator rules: {calls}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn numbered_lists_rule_lines_and_tells_absent_inactive_and_stuck_apart() {
    let _guard = FIXTURE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = temp_dir("numbered");
    let ufw = dir.join("ufw");
    let second = Duration::from_secs(1);
    let read = |script: &str| {
        fs::write(&ufw, format!("#!/bin/sh\n{script}\n")).expect("write fake ufw");
        fs::set_permissions(&ufw, fs::Permissions::from_mode(0o755)).expect("chmod fake ufw");
        numbered_with(ufw.to_str().expect("path"), second)
    };
    assert_eq!(
        numbered_with(dir.join("none").to_str().expect("path"), second).unwrap(),
        Section::without(Status::Absent)
    );
    assert_eq!(
        read("echo 'Status: inactive'").unwrap(),
        Section::without(Status::Inactive)
    );
    let listed = read(
        r#"[ "$*" = "status numbered" ] || exit 2
cat <<'END'
Status: active

     To                         Action      From
     --                         ------      ----
[ 1] 22/tcp                     ALLOW IN    Anywhere
[10] 5432/tcp on wg0            DENY IN     192.0.2.7                  # reports

END"#,
    );
    assert_eq!(
        listed.unwrap().items.unwrap(),
        [
            "[ 1] 22/tcp                     ALLOW IN    Anywhere",
            "[10] 5432/tcp on wg0            DENY IN     192.0.2.7                  # reports",
        ]
    );
    assert_eq!(
        read("echo 'Status: active'").unwrap(),
        Section::ok(Vec::new(), false)
    );
    assert!(read("echo 'You need to be root'; exit 1").is_err());
    let stuck = read("exec sleep 30").unwrap_err();
    assert_eq!(stuck.kind(), io::ErrorKind::TimedOut);
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

/// Each command alone would end in time. Together they may not take longer than the caller has.
#[test]
fn cluster_lan_ufw_sync_ends_by_its_deadline() {
    let _fixture = FIXTURE_LOCK.lock().unwrap();
    let dir = temp_dir("deadline");
    let ufw = dir.join("ufw");
    fs::write(
        &ufw,
        "#!/bin/sh\necho \"$*\" >> \"$0.log\"\ncase $1 in status) echo 'Status: active';; show) ;; *) exec sleep 30;; esac\n",
    )
    .unwrap();
    fs::set_permissions(&ufw, fs::Permissions::from_mode(0o755)).unwrap();
    let peers = [40, 41].map(|last| ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, last),
        protocol: ClusterLanProtocol::Udp,
        port: NonZeroU16::new(51820).unwrap(),
    });
    let started = Instant::now();
    let sync = |left| {
        let until = Some(Instant::now() + left);
        sync_cluster_lan_with(
            ufw.to_str().unwrap(),
            "orbit",
            &peers,
            ClusterLanStep::Replace,
            until,
            &Mutex::default(),
        )
        .unwrap_err()
    };
    let error = sync(Duration::from_secs(1));
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
    assert!(started.elapsed() < Duration::from_secs(20));
    let log = || fs::read_to_string(dir.join("ufw.log")).unwrap();
    assert_eq!(
        log().lines().count(),
        3,
        "it starts no further command: {}",
        log()
    );
    assert_eq!(sync(Duration::ZERO).kind(), io::ErrorKind::TimedOut);
    assert_eq!(log().lines().count(), 3);
    fs::remove_dir_all(dir).unwrap();
}

/// Every step with the real program, among rules that are not Orbit's.
#[test]
#[ignore = "requires root and an active ufw in disposable mount and network namespaces"]
fn the_real_ufw_takes_every_step_and_keeps_its_other_rules() {
    let sync = |allows: &[ClusterLanAllow], step, change: &Mutex<ClusterLanChange>| {
        let until = Some(Instant::now() + Duration::from_secs(8));
        sync_cluster_lan("orbit", allows, step, until, change).unwrap()
    };
    let replace = |allows: &[ClusterLanAllow]| {
        sync(allows, ClusterLanStep::Replace, &Mutex::default());
    };
    let rules = || {
        let text = run(UFW, &["show", "added"]).unwrap().unwrap();
        let rules = text.lines().filter(|line| line.starts_with("ufw "));
        rules.map(str::to_owned).collect::<BTreeSet<_>>()
    };
    let router = |last| {
        [80, 443].map(|port| ClusterLanAllow {
            source: Ipv4Addr::new(192, 168, 6, last),
            protocol: ClusterLanProtocol::Tcp,
            port: NonZeroU16::new(port).unwrap(),
        })
    };
    assert!(is_active().unwrap());
    for foreign in [
        &["allow", "22/tcp", "comment", "ops"][..],
        &["deny", "from", "192.0.2.7", "to", "any", "port", "9000"],
    ] {
        run(UFW, foreign).unwrap().unwrap();
    }
    let foreign = rules();
    replace(&router(20));
    let former = rules();
    assert_eq!(former.len(), foreign.len() + 2);

    // Taken back after a deletion that got only half way, and with rules on the ledger whose command changed nothing.
    let change = Mutex::new(ClusterLanChange {
        confirmed: router(20).to_vec(),
        ..ClusterLanChange::default()
    });
    let added = sync(&router(21), ClusterLanStep::Add, &change);
    assert_eq!(added.stale, router(20));
    assert_eq!(rules().len(), foreign.len() + 4);
    sync(&added.stale[..1], ClusterLanStep::Delete, &change);
    change.lock().unwrap().missing.push(added.stale[1]);
    change.lock().unwrap().added.push(router(22)[0]);
    sync(&[], ClusterLanStep::Undo, &change);
    assert_eq!(rules(), former);

    let change = Mutex::default();
    let added = sync(&router(21), ClusterLanStep::Add, &change);
    sync(&added.stale, ClusterLanStep::Delete, &change);
    assert_eq!(rules().len(), foreign.len() + 2);
    assert!(!rules().iter().any(|rule| rule.contains("192.168.6.20")));
    replace(&[]);
    assert_eq!(rules(), foreign);
}

/// What `ufw` did and how fast it was decide how long the way back is kept free.
#[test]
fn a_change_keeps_the_time_that_taking_it_back_needs() {
    let start = Instant::now();
    let back = start + Duration::from_secs(28);
    let rules = |count: u8| {
        let rule = |last| ClusterLanAllow {
            source: Ipv4Addr::new(192, 168, 6, last),
            protocol: ClusterLanProtocol::Udp,
            port: NonZeroU16::new(51820).unwrap(),
        };
        (1..=count).map(rule).collect::<Vec<_>>()
    };
    let change = |took: &[(Verb, u64)], any, added, deleted| {
        let mut change = ClusterLanChange {
            added: rules(added),
            missing: rules(deleted),
            any: Duration::from_millis(any),
            ..ClusterLanChange::new(Vec::new(), back)
        };
        for &(verb, millis) in took {
            let time = Duration::from_millis(millis);
            change.took(verb, time);
            change.any = change.any.max(time);
        }
        change
    };
    let (allow, delete) = (Verb::Allow, Verb::Delete);
    for (took, any, added, deleted, needs) in [
        (&[][..], 900, 0, 0, 0),
        // Both are measured, and neither counts as faster than any command.
        (&[(allow, 900), (delete, 900)], 100, 16, 2, 18 * 900),
        (&[(allow, 900), (delete, 200)], 900, 16, 2, 18 * 900),
        // One is: the other is at least as slow as any command, and twice as slow as this one.
        (&[(delete, 500)], 500, 0, 10, 10 * 1000),
        (&[(delete, 200)], 900, 0, 16, 16 * 900),
        (&[(allow, 900)], 900, 9, 0, 9 * 1800),
        (&[], 300, 1, 0, 600),
        // The host got busier since the way back was measured: it is slower too, by as much.
        (
            &[(delete, 500), (allow, 500), (delete, 1200)],
            500,
            0,
            10,
            10 * 1200,
        ),
        (
            &[(delete, 500), (allow, 800), (delete, 1000)],
            500,
            0,
            10,
            10 * 1600,
        ),
        (
            &[(allow, 300), (delete, 600), (allow, 900)],
            300,
            10,
            0,
            10 * 1800,
        ),
        // A faster command in between says nothing.
        (
            &[(delete, 500), (allow, 800), (allow, 100), (delete, 1000)],
            0,
            0,
            10,
            10 * 1600,
        ),
        // Once it was measured again, that is what counts.
        (
            &[(delete, 500), (allow, 500), (delete, 1200), (allow, 1300)],
            0,
            0,
            10,
            10 * 1300,
        ),
    ] {
        let change = change(took, any, added, deleted);
        let needs = Duration::from_millis(needs * 5 / 4);
        assert_eq!(change.undo_by(), back.checked_sub(needs), "{change:?}");
    }
    // It starts nothing that it could not take back.
    let change = Mutex::new(ClusterLanChange {
        any: Duration::from_millis(900),
        ..ClusterLanChange::new(rules(2), start + Duration::from_secs(2))
    });
    let refused = sync_cluster_lan_with(
        "/none",
        "orbit",
        &rules(2),
        ClusterLanStep::Delete,
        None,
        &change,
    )
    .unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::TimedOut);
    assert_eq!(change.lock().unwrap().missing, Vec::new());
}

/// A change that never saw the way back runs it once. A confirmed rule that was missing before is there afterwards, also
/// when the change asked for it too.
#[test]
fn a_change_measures_the_way_back_and_goes_back_to_the_confirmed_rules() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let dir = temp_dir("way-back");
    let ufw = fake_ufw(&dir);
    let peer = |last| ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, last),
        protocol: ClusterLanProtocol::Udp,
        port: NonZeroU16::new(51820).unwrap(),
    };
    let rules = || -> BTreeSet<String> {
        let text = fs::read_to_string(dir.join("rules")).unwrap();
        text.lines().map(str::to_owned).collect()
    };
    let deletions = || -> Vec<bool> {
        let calls = fs::read_to_string(dir.join("calls")).unwrap();
        fs::remove_file(dir.join("calls")).unwrap();
        let edits = calls.lines().filter(|line| line.contains("comment"));
        edits.map(|line| line.contains("delete")).collect()
    };
    let confirmed: Vec<_> = (1..=4).map(peer).collect();
    let sync = |allows: &[ClusterLanAllow], step, change: &Mutex<ClusterLanChange>| {
        sync_cluster_lan_with(&ufw, "orbit", allows, step, None, change).unwrap()
    };
    fs::write(dir.join("rules"), "ufw allow 22/tcp comment 'host-ssh'\n").unwrap();
    sync(&confirmed, ClusterLanStep::Replace, &Mutex::default());
    let before = rules();
    // Someone deleted two of them. The change asks for one of these, and for three new ones.
    sync(&confirmed[..2], ClusterLanStep::Replace, &Mutex::default());
    deletions();
    let back = Instant::now() + Duration::from_secs(60);
    let change = Mutex::new(ClusterLanChange::new(confirmed.clone(), back));
    let next = [peer(3), peer(11), peer(12), peer(13)];
    let stale = sync(&next, ClusterLanStep::Add, &change).stale;
    assert_eq!(stale, confirmed[..2]);
    assert_eq!(deletions(), [false, false, true, false, false, false]);
    sync(&stale, ClusterLanStep::Delete, &change);
    assert_eq!(deletions(), [true, true], "both are measured");
    assert_eq!(rules().len(), 1 + next.len());
    sync(&[], ClusterLanStep::Undo, &change);
    assert_eq!(rules(), before);
    fs::remove_dir_all(dir).unwrap();
}
