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
fn ensures_exact_two_scoped_bridge_rules_and_is_idempotent() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let dir = temp_dir("ensure");
    let ufw = fake_ufw(&dir);
    fs::write(dir.join("rules"), "ufw allow 22/tcp comment 'host-ssh'\n").expect("seed");

    assert!(status(&ufw).unwrap());
    assert!(bridge_rules(&ufw, "orbitomegainst0", Change::Ensure).unwrap());

    let rules = fs::read_to_string(dir.join("rules")).expect("read rules");
    let lines: Vec<&str> = rules.lines().collect();
    assert_eq!(
        lines,
        [
            "ufw allow 22/tcp comment 'host-ssh'",
            "ufw allow in on orbitomegainst0 comment 'orbitomegainst0-in'",
            "ufw route allow in on orbitomegainst0 out on docker0 comment 'orbitomegainst0-docker'",
        ]
    );
    assert!(
        !rules.contains("to any"),
        "coexistence rules must never open `to any`"
    );

    // Repeating is a no-op.
    assert!(!bridge_rules(&ufw, "orbitomegainst0", Change::Ensure).unwrap());

    // Removal deletes only our two rules, using `route delete` for the route rule.
    assert!(bridge_rules(&ufw, "orbitomegainst0", Change::Remove).unwrap());
    assert_eq!(
        fs::read_to_string(dir.join("rules")).expect("read after remove"),
        "ufw allow 22/tcp comment 'host-ssh'\n"
    );
    let calls = fs::read_to_string(dir.join("calls")).expect("read calls");
    assert!(
        calls.contains("--force delete allow in on orbitomegainst0 comment orbitomegainst0-in")
    );
    assert!(calls.contains(
        "--force route delete allow in on orbitomegainst0 out on docker0 comment orbitomegainst0-docker"
    ));
    assert!(!bridge_rules(&ufw, "orbitomegainst0", Change::Remove).unwrap());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn inactive_or_missing_ufw_is_a_clean_noop() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let dir = temp_dir("inactive");
    let ufw = fake_ufw(&dir);
    fs::write(dir.join("inactive"), b"").expect("mark inactive");

    assert!(!status(&ufw).unwrap());
    assert!(!bridge_rules(&ufw, "orbitinst0", Change::Ensure).unwrap());
    assert!(!dir.join("rules").exists());

    assert!(!status("/nonexistent/ufw-binary").unwrap());
    assert!(!bridge_rules("/nonexistent/ufw-binary", "orbitinst0", Change::Ensure).unwrap());
    assert!(!bridge_rules("/nonexistent/ufw-binary", "orbitinst0", Change::Remove).unwrap());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_invalid_bridge_names() {
    for bad in ["", "bad name", "way-too-long-bridge-name", "br-*", "a/b"] {
        assert!(
            bridge_rules("/nonexistent/ufw", bad, Change::Ensure).is_err(),
            "{bad}"
        );
        assert!(
            bridge_rules("/nonexistent/ufw", bad, Change::Remove).is_err(),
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
        let err = bridge_rules(&ufw, "orbitinst0", Change::Ensure).unwrap_err();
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
fn ensures_and_removes_scoped_lan_peer_rule_idempotently() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let dir = temp_dir("lan-peer");
    let ufw = fake_ufw(&dir);
    fs::write(dir.join("rules"), "ufw allow 22/tcp comment 'host-ssh'\n").expect("seed");

    let peer = LanPeerPort {
        source: "10.0.0.10".parse().unwrap(),
        port: std::num::NonZeroU16::new(20_180).unwrap(),
    };
    assert!(
        lan_peer_rule(
            &ufw,
            "orbit",
            "split-svc:90:ssr:20180",
            peer,
            Change::Ensure
        )
        .unwrap()
    );
    let rules = fs::read_to_string(dir.join("rules")).expect("read rules");
    let lines: Vec<&str> = rules.lines().collect();
    assert_eq!(
        lines,
        [
            "ufw allow 22/tcp comment 'host-ssh'",
            "ufw allow from 10.0.0.10 to any port 20180 proto tcp comment 'orbit-lan-peer:split-svc:90:ssr:20180'",
        ]
    );

    // Repeating is a no-op.
    assert!(
        !lan_peer_rule(
            &ufw,
            "orbit",
            "split-svc:90:ssr:20180",
            peer,
            Change::Ensure
        )
        .unwrap()
    );

    // Removal deletes only the matching peer rule.
    assert!(
        lan_peer_rule(
            &ufw,
            "orbit",
            "split-svc:90:ssr:20180",
            peer,
            Change::Remove
        )
        .unwrap()
    );
    assert_eq!(
        fs::read_to_string(dir.join("rules")).expect("read after remove"),
        "ufw allow 22/tcp comment 'host-ssh'\n"
    );
    let calls = fs::read_to_string(dir.join("calls")).expect("read calls");
    assert!(calls.contains(
        "--force delete allow from 10.0.0.10 to any port 20180 proto tcp comment orbit-lan-peer:split-svc:90:ssr:20180"
    ));
    assert!(
        !lan_peer_rule(
            &ufw,
            "orbit",
            "split-svc:90:ssr:20180",
            peer,
            Change::Remove
        )
        .unwrap()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn lan_peer_rule_rejects_public_ips_and_invalid_identifiers_and_noops_when_inactive() {
    let _guard = FIXTURE_LOCK.lock().unwrap();
    let public_peer = LanPeerPort {
        source: "203.0.113.10".parse().unwrap(),
        port: std::num::NonZeroU16::new(20_180).unwrap(),
    };
    assert!(
        lan_peer_rule(
            "/nonexistent/ufw",
            "orbit",
            "split-svc:1:ssr:20180",
            public_peer,
            Change::Ensure
        )
        .is_err()
    );
    let private_peer = LanPeerPort {
        source: "10.0.0.10".parse().unwrap(),
        port: std::num::NonZeroU16::new(20_180).unwrap(),
    };
    for bad_prefix in ["", "bad prefix", "orbit'quote"] {
        assert!(
            lan_peer_rule(
                "/nonexistent/ufw",
                bad_prefix,
                "split-svc:1:ssr:20180",
                private_peer,
                Change::Ensure
            )
            .is_err()
        );
    }
    for bad_key in ["", "bad key", "a'b", "a/b"] {
        assert!(
            lan_peer_rule(
                "/nonexistent/ufw",
                "orbit",
                bad_key,
                private_peer,
                Change::Ensure
            )
            .is_err()
        );
    }

    let dir = temp_dir("lan-peer-inactive");
    let ufw = fake_ufw(&dir);
    fs::write(dir.join("inactive"), b"").expect("mark inactive");
    assert!(
        !lan_peer_rule(
            &ufw,
            "orbit",
            "split-svc:1:ssr:20180",
            private_peer,
            Change::Ensure
        )
        .unwrap()
    );
    assert!(
        !lan_peer_rule(
            "/nonexistent/ufw",
            "orbit",
            "split-svc:1:ssr:20180",
            private_peer,
            Change::Ensure
        )
        .unwrap()
    );
    let _ = fs::remove_dir_all(&dir);
}
