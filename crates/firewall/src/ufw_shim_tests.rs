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

/// Both steps: afterwards `ufw` holds exactly these rules of Orbit's.
fn replace(
    ufw: &str,
    prefix: &str,
    allows: &[ClusterLanAllow],
    until: Option<Instant>,
) -> io::Result<ClusterLanSync> {
    let mut sync = sync_cluster_lan_with(ufw, prefix, allows, ClusterLanStep::Add, until)?;
    let stale = std::mem::take(&mut sync.stale);
    let step = ClusterLanStep::Delete;
    sync.changed |= sync_cluster_lan_with(ufw, prefix, &stale, step, until)?.changed;
    Ok(sync)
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

    let first = replace(&ufw, "orbit", &[wg, caddy, public], None).unwrap();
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
    assert!(!replace(&ufw, "orbit", &[wg, caddy], None).unwrap().changed);

    // Beside the former rules the new one is added, and those that are not asked for are named.
    let wg_new = ClusterLanAllow {
        source: Ipv4Addr::new(192, 168, 6, 41),
        ..wg
    };
    let text = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
    let step = |allows: &[ClusterLanAllow], step| {
        fs::remove_file(dir.join("calls")).unwrap();
        sync_cluster_lan_with(&ufw, "orbit", allows, step, None).unwrap()
    };
    let added = step(&[wg_new], ClusterLanStep::Add);
    assert!(added.changed);
    assert_eq!(added.stale, [caddy, wg]);
    for kept in ["192.168.6.40", "8443", "192.168.6.41"] {
        assert!(text("rules").contains(kept), "{kept}: {}", text("rules"));
    }
    assert!(!text("calls").contains("delete"), "{}", text("calls"));
    // Those are deleted without another look, and one that is gone already is no error.
    for _ in 0..2 {
        assert!(step(&added.stale, ClusterLanStep::Delete).changed);
        assert!(!text("rules").contains("192.168.6.40") && !text("rules").contains("8443"));
        assert_eq!(text("calls").lines().count(), 2, "{}", text("calls"));
    }

    // Only stale orbit-cluster-lan rules are gone, and unrelated rules are intact.
    assert!(!replace(&ufw, "orbit", &[wg_new], None).unwrap().changed);
    let rules = fs::read_to_string(dir.join("rules")).unwrap();
    assert!(rules.contains("ufw allow 22/tcp comment 'host-ssh'"));
    assert!(rules.contains("comment 'other-cluster-lan:192.168.6.99:udp:51820'"));
    assert!(!rules.contains("192.168.6.40"));
    assert!(!rules.contains("8443"));
    assert!(rules.contains("192.168.6.41"));

    // Clearing removes the remaining orbit-cluster-lan rule only.
    assert!(replace(&ufw, "orbit", &[], None).unwrap().changed);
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

    let sync = replace(
        &ufw,
        "orbit",
        &[
            covered_by_allow,
            blocked_by_deny,
            iface_scoped_peer,
            fresh_peer,
        ],
        None,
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
    let cleanup = replace(&ufw, "orbit", &[], None).unwrap();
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
        replace(ufw.to_str().unwrap(), "orbit", &peers, until).unwrap_err()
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
    let sync = |allows: &[ClusterLanAllow], step| {
        let until = Some(Instant::now() + Duration::from_secs(8));
        sync_cluster_lan("orbit", allows, step, until).unwrap()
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
    sync(&router(20), ClusterLanStep::Add);
    let former = rules();
    assert_eq!(former.len(), foreign.len() + 2);

    let added = sync(&router(21), ClusterLanStep::Add);
    assert_eq!(added.stale, router(20));
    assert_eq!(rules().len(), foreign.len() + 4);
    // Once more: a rule that is gone already is no error, and one that is there is not added twice.
    for _ in 0..2 {
        sync(&added.stale, ClusterLanStep::Delete);
        assert!(!sync(&router(21), ClusterLanStep::Add).changed);
    }
    assert_eq!(rules().len(), foreign.len() + 2);
    assert!(!rules().iter().any(|rule| rule.contains("192.168.6.20")));
    let left = sync(&[], ClusterLanStep::Add).stale;
    sync(&left, ClusterLanStep::Delete);
    assert_eq!(rules(), foreign);
}

/// What `ufw status numbered` prints for rules with these comments, in its own columns.
fn printed(rules: &[(&str, &str, &str, &str)]) -> String {
    const HEADING: &str = "
     To                         Action      From
     --                         ------      ----
";
    if rules.is_empty() {
        return "Status: active\n".into();
    }
    let lines = rules.iter().enumerate();
    let lines = lines.map(|(at, (to, action, from, comment))| {
        let comment = match *comment {
            "" => String::new(),
            comment => format!(" # {comment}"),
        };
        format!("[{:2}] {to:<26} {action:<12}{from:<26}{comment}\n", at + 1)
    });
    format!("Status: active\n{HEADING}{}\n", lines.collect::<String>())
}

fn commented(comments: &[&str]) -> String {
    let rules: Vec<_> = comments
        .iter()
        .map(|comment| ("22/tcp", "ALLOW IN", "Anywhere", *comment))
        .collect();
    printed(&rules)
}

/// The comments that are left of `comments` once Orbit's own rules are gone.
fn left<'a>(comments: &[&'a str], prefix: &str, bridge: &str) -> Vec<&'a str> {
    let rules = unowned_rules(&commented(comments), prefix, bridge)
        .unwrap()
        .unwrap();
    let of = |rule: &String| {
        let mut all = comments.iter();
        *all.find(|comment| rule.ends_with(&format!(" # {}", comment.trim_end())))
            .unwrap()
    };
    rules.iter().map(of).collect()
}

#[test]
fn unowned_rules_keep_their_text_order_and_duplicates_whatever_their_numbers() {
    let ssh = ("22/tcp", "ALLOW IN", "Anywhere", "ops  ssh");
    let v6 = ("22/tcp (v6)", "ALLOW IN", "Anywhere (v6)", "ops  ssh");
    let deny = ("5432/tcp on wg0", "DENY IN", "192.0.2.7", "");
    let route = ("Anywhere on eth1", "ALLOW FWD", "Anywhere on eth0", "");
    let own = (
        "Anywhere on orbitinst0",
        "ALLOW IN",
        "Anywhere",
        "orbitinst0-in",
    );
    let read = |rules: &[_]| {
        unowned_rules(&printed(rules), "orbit", "orbitinst0")
            .unwrap()
            .unwrap()
    };
    let alone = read(&[ssh, deny, ssh, route, v6]);
    assert_eq!(
        alone,
        [
            "22/tcp                     ALLOW IN    Anywhere                   # ops  ssh",
            "5432/tcp on wg0            DENY IN     192.0.2.7",
            "22/tcp                     ALLOW IN    Anywhere                   # ops  ssh",
            "Anywhere on eth1           ALLOW FWD   Anywhere on eth0",
            "22/tcp (v6)                ALLOW IN    Anywhere (v6)              # ops  ssh",
        ]
    );
    // Orbit's own rules change the numbers of the others, up to ones of two digits, and nothing else.
    let mut mixed = vec![own; 9];
    mixed.extend([ssh, own, deny, ssh, own, route, v6, own]);
    assert_eq!(read(&mixed), alone);
    let digest = |rules: &[String]| Digest::of(rules.join("\n").as_bytes());
    assert_ne!(digest(&read(&[deny, ssh, ssh, route, v6])), digest(&alone));
    assert_ne!(digest(&read(&[ssh, deny, route, v6])), digest(&alone));
    // An active `ufw` without any rule prints no heading, and one with Orbit's alone has none of others either.
    for none in [&[][..], &[own][..]] {
        assert_eq!(read(none), Vec::<String>::new());
    }
    assert_eq!(
        digest(&[]).to_string(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    // The audit cuts a line at 256 bytes. This one counts whole.
    let long = "é".repeat(4096);
    let rules = read(&[("22/tcp", "ALLOW IN", "Anywhere", &long)]);
    assert!(rules[0].ends_with(&long));
}

/// As `ufw` 0.36.2 printed them.
#[test]
fn rows_of_every_kind_that_ufw_prints_are_rules() {
    let rows = [
        "22/tcp                     ALLOW IN    Anywhere                   # ops",
        "25/tcp                     DENY OUT    Anywhere                   (log, out)",
        "192.0.2.7                  ALLOW OUT   53 on lo                   (out)",
        "Anywhere on eth0           ALLOW FWD   Anywhere on eth1",
        "Anywhere                   ALLOW IN    192.0.2.9/udp",
        "25/tcp (v6)                DENY OUT    Anywhere (v6)              (log, out)",
        "OpenSSH                    LIMIT IN    Anywhere                   (log-all)",
    ];
    let one = commented(&["x"]);
    let heading = one.split("[ 1]").next().unwrap();
    let numbered = rows.iter().enumerate();
    let numbered = numbered.map(|(at, row)| format!("[ {}] {row}\n", at + 1));
    let text = format!("{heading}{}\n", numbered.collect::<String>());
    let read = unowned_rules(&text, "orbit", "orbitinst0");
    assert_eq!(read.unwrap().unwrap(), rows);
}

#[test]
fn only_the_exact_tags_of_this_installation_are_its_own() {
    let own = [
        "orbit:rule-1",
        "orbit:legacy cluster",
        "orbit-cluster-lan:192.168.6.40:udp:51820",
        "orbit-cluster-lan:10.0.0.7:tcp:8443",
        "orbitinst0-in",
        "orbitinst0-docker",
        "orbitinst0-wireguard",
    ];
    assert_eq!(left(&own, "orbit", "orbitinst0"), Vec::<&str>::new());
    let foreign = [
        // Another program, another installation, or a person.
        "orbit",
        "orbit-proxy",
        "orbital-media",
        "orbital:media",
        "orbit-alt:rule-1",
        "orbit-alt-cluster-lan:192.168.6.40:udp:51820",
        "orbitaltinst0-in",
        "ORBIT:rule-1",
        "my orbit:rule-1",
        // Lookalikes of the bridge's.
        "orbitinst0",
        "orbitinst0-input",
        "orbitinst01-in",
        "orbitinst0-in ",
        " orbitinst0-in",
        "xorbitinst0-in",
        "orbitinst0-wireguard-2",
        "orbit-in",
        // No such peer, or not as Orbit writes it.
        "orbit-cluster-lan",
        "orbit-cluster-lan:",
        "orbit-cluster-lan:192.168.6.40:udp",
        "orbit-cluster-lan:192.168.6.40:udp:0",
        "orbit-cluster-lan:192.168.6.40:udp:051820",
        "orbit-cluster-lan:192.168.6.40:sctp:51820",
        "orbit-cluster-lan:192.168.6.40:udp:51820:x",
        "orbit-cluster-lan:203.0.113.5:udp:51820",
        "orbit-cluster-lan:192.168.6.0/24:udp:51820",
        // Nobody can tell where these comments start.
        "ops # orbit:rule-1",
        "orbit:rule-1 # ops",
        "orbit:",
    ];
    assert_eq!(left(&foreign, "orbit", "orbitinst0"), foreign);
    assert_eq!(left(&["orbit:  "], "orbit", "orbitinst0"), ["orbit:  "]);

    // Under the other installation it is the other way round.
    let both = [
        "orbit:rule-1",
        "orbit-alt:rule-1",
        "orbit-cluster-lan:10.0.0.7:tcp:8443",
        "orbit-alt-cluster-lan:10.0.0.7:tcp:8443",
        "orbitinst0-in",
        "orbitaltinst0-in",
        "orbitaltinst0-docker",
        "orbitaltinst0-wireguard",
    ];
    assert_eq!(
        left(&both, "orbit-alt", "orbitaltinst0"),
        [both[0], both[2], both[4]]
    );
    assert_eq!(
        left(&both, "orbit", "orbitinst0"),
        [both[1], both[3], both[5], both[6], both[7]]
    );
}

#[test]
fn rules_that_ufw_did_not_print_whole_are_an_error_that_repeats_none() {
    let whole = commented(&["ops", "synthetic-word-1", "last"]);
    let read = |text: &str| unowned_rules(text, "orbit", "orbitinst0");
    assert_eq!(read(&whole).unwrap().unwrap().len(), 3);
    assert_eq!(read("Status: inactive\n"), Ok(None));
    assert_eq!(read("Status: active\n"), Ok(Some(Vec::new())));
    let heading = whole.split("[ 1]").next().unwrap();
    let rule = "22/tcp                     ALLOW IN    Anywhere";
    for wrong in [
        String::new(),
        "Status: active".into(),
        "Status: later\n".into(),
        "Firewall not loaded\n".into(),
        // Cut within the last rule, after each whole one, and after the heading.
        whole.trim_end().into(),
        whole.split("[ 2]").next().unwrap().into(),
        whole.split("[ 3]").next().unwrap().into(),
        whole.strip_suffix('\n').unwrap().into(),
        heading.into(),
        // Without rules `ufw` prints one line, and not the empty one after it.
        "Status: active\n\n".into(),
        "Status: active\n\n\n".into(),
        format!("{whole}\n"),
        // A row without where to, without where from, or without both, with and without what `ufw` adds behind it.
        whole.replace("22/tcp", "      "),
        whole.replace("Anywhere", "        "),
        whole.replace(
            "Anywhere                  ",
            "                           (log, out)",
        ),
        format!("{heading}[ 1] ALLOW IN\n\n"),
        format!("{heading}[ 1] ALLOW IN # synthetic\n\n"),
        format!("{heading}[ 1] 22/tcp ALLOW IN\n\n"),
        // The heading is another one, or not there.
        format!("Status: active\n\n[ 1] {rule}\n"),
        whole.replace("Action", "Aktion"),
        // A number is left out, comes twice or is none.
        whole.replace("[ 2]", "[ 3]"),
        whole.replace("[ 2]", "[ 1]"),
        whole.replace("[ 2]", "[xx]"),
        whole.replace("[ 2]", "2"),
        // A comment of more than one line.
        whole.replace("synthetic-word-1", "synthetic\n-word-1"),
        whole.replace("synthetic-word-1", "synthetic\n\n[ 3] word"),
        // No action, or no direction.
        whole.replace("ALLOW IN", "ALLOW"),
        whole.replace("ALLOW IN", "PASS IN"),
        format!("{whole}[ 4] {rule}\n"),
    ] {
        let error = read(&wrong).expect_err(&wrong);
        assert!(!error.contains("synthetic"), "{error}");
    }
}

/// `ufw` as version 0.36 switches: its setting and its chains each in a file of their own. A `disable` that was cut off
/// leaves chains that are flushed, and `enable` takes any for a firewall that runs. It says that it failed only when `ufw`
/// was disabled before.
fn switched_ufw(dir: &Path) -> Program {
    let ufw = dir.join("ufw");
    let script = r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
echo "$*" >> calls
case "$*" in
status) [ ! -e status-error ] || exit 4
    if [ -s chains ]; then echo "Status: active"; else echo "Status: inactive"; fi ;;
"status numbered") cat numbered ;;
disable) echo no > enabled
    [ ! -e stuck ] || exit 1
    : > chains ;;
"--force enable") was=$(cat enabled); echo yes > enabled
    [ ! -s chains ] || exit 0
    if [ -e refuse ]; then
        [ "$was" = yes ] || { echo no > enabled; echo "ERROR: synthetic" >&2; exit 1; }
        exit 0
    fi
    echo rules > chains ;;
*) exit 2 ;;
esac
"#;
    fs::write(&ufw, script).unwrap();
    fs::set_permissions(&ufw, fs::Permissions::from_mode(0o755)).unwrap();
    let settings = ["ufw.conf", "default"].map(|name| dir.join(name));
    fs::write(&settings[0], "# /etc/ufw/ufw.conf\nENABLED=yes\n").unwrap();
    fs::write(&settings[1], "#MANAGE_BUILTINS=yes\nMANAGE_BUILTINS=no\n").unwrap();
    fs::write(dir.join("enabled"), "yes\n").unwrap();
    fs::write(dir.join("chains"), "rules\n").unwrap();
    fs::write(dir.join("numbered"), commented(&["ops"])).unwrap();
    Program {
        ufw: ufw.display().to_string(),
        settings,
    }
}

#[test]
fn fake_ufw_comes_back_whole_after_a_disable_that_was_cut_off_or_fails_and_says_so() {
    let _guard = FIXTURE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = temp_dir("switched");
    let ufw = switched_ufw(&dir);
    let set = |name: &str, text: &str| fs::write(dir.join(name), text).unwrap();
    let is = |enabled: &str, chains: &str| {
        let text = |name| fs::read_to_string(dir.join(name)).unwrap();
        assert_eq!(
            (text("enabled").trim(), text("chains").trim()),
            (enabled, chains)
        );
    };
    ufw.disable().unwrap();
    assert!(!ufw.is_active().unwrap());
    is("no", "");
    ufw.disable().unwrap();
    ufw.restore().unwrap();
    is("yes", "rules");

    // Whatever a killed command left, all rules are back afterwards.
    for (enabled, chains) in [
        ("no", "flushed"),
        ("yes", "flushed"),
        ("yes", ""),
        ("no", "rules"),
    ] {
        set("enabled", enabled);
        set("chains", chains);
        ufw.restore().unwrap();
        is("yes", "rules");
    }

    set("stuck", "");
    ufw.disable().unwrap_err();
    ufw.restore().unwrap_err();
    is("no", "rules");
    fs::remove_file(dir.join("stuck")).unwrap();
    set("refuse", "");
    set("enabled", "yes");
    ufw.restore().unwrap_err();
    is("no", "");
    fs::remove_file(dir.join("refuse")).unwrap();
    set("status-error", "");
    ufw.restore().unwrap_err();
    ufw.disable().unwrap_err();
    // No way back takes more calls than its time limit counts.
    fs::remove_file(dir.join("status-error")).unwrap();
    fs::remove_file(dir.join("calls")).unwrap();
    ufw.restore().unwrap();
    let calls = fs::read_to_string(dir.join("calls")).unwrap();
    assert_eq!(
        u32::try_from(calls.lines().count()),
        Ok(LONGEST_STEP),
        "{calls}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fake_ufw_rules_are_read_whole_or_refused() {
    let _guard = FIXTURE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = temp_dir("switched");
    let ufw = switched_ufw(&dir);
    let read = || ufw.unowned("orbit", "orbitinst0");
    let set = |name: &str, bytes: &[u8]| fs::write(dir.join(name), bytes).unwrap();
    let held = read().unwrap();
    assert_eq!(held.rules.len(), 1);
    assert_eq!(held.digest, Digest::of(held.rules[0].as_bytes()));
    assert!(!format!("{held:?}").contains("ops"), "{held:?}");

    for (output, code) in [
        (&b"Status: inactive\n"[..], "firewall.ufw_inactive"),
        (b"Status: active\n\n     To", "firewall.ufw_unreadable"),
        // Cut after a whole row.
        (
            commented(&["ops", "more"])
                .split("[ 2]")
                .next()
                .unwrap()
                .as_bytes(),
            "firewall.ufw_unreadable",
        ),
        (
            &[
                b"Status: active\n\n[ 1] 22/tcp ALLOW IN Anywhere # ",
                &[0xff, b'\n'][..],
            ]
            .concat(),
            "firewall.ufw_unreadable",
        ),
        // More than one call may print.
        (
            commented(&["x".repeat(UFW_OUTPUT).as_str()]).as_bytes(),
            "firewall.ufw_unreadable",
        ),
    ] {
        set("numbered", output);
        assert_eq!(read().unwrap_err().code, code);
    }
    set("numbered", commented(&[]).as_bytes());
    assert_eq!(read().unwrap().digest, Digest::of(b""));
    let none = Program {
        ufw: "/nonexistent/ufw".into(),
        ..ufw.clone()
    };
    let error = none.unowned("orbit", "orbitinst0").unwrap_err();
    assert_eq!(error.code, "firewall.ufw_inactive");

    // `ufw.conf` is read after the defaults, and the last line of a file counts.
    for (conf, defaults, flushes) in [
        ("ENABLED=yes\n", "MANAGE_BUILTINS=yes\n", true),
        (
            "ENABLED=yes\n",
            "MANAGE_BUILTINS=no\nMANAGE_BUILTINS=\"yes\" # all\n",
            true,
        ),
        ("MANAGE_BUILTINS=no\n", "MANAGE_BUILTINS=yes\n", false),
        ("MANAGE_BUILTINS='yes'\n", "MANAGE_BUILTINS=no\n", true),
        ("ENABLED=yes\n", "IPV6=yes\n", false),
    ] {
        set("ufw.conf", conf.as_bytes());
        set("default", defaults.as_bytes());
        let code = read().err().map(|error| error.code);
        let expected = flushes.then_some("firewall.ufw_manages_builtins");
        assert_eq!(code, expected, "{conf}{defaults}");
    }
    fs::remove_file(dir.join("default")).unwrap();
    set("ufw.conf", b"ENABLED=yes\n");
    assert_eq!(read().unwrap_err().code, "firewall.ufw_unreadable");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_shown_rule_has_only_its_comment_changed() {
    let hide = |_: &str| "hidden".to_owned();
    assert_eq!(
        with_comment("22/tcp ALLOW IN Any # a # b", hide),
        "22/tcp ALLOW IN Any # hidden"
    );
    assert_eq!(
        with_comment("22/tcp ALLOW IN Any", hide),
        "22/tcp ALLOW IN Any"
    );
}
