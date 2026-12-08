use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::*;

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
    let dir = temp_dir("ensure");
    let ufw = fake_ufw(&dir);
    fs::write(dir.join("rules"), "ufw allow 22/tcp comment 'host-ssh'\n").expect("seed");

    assert!(is_active_with(&ufw));
    assert_eq!(ensure_bridge_with("orbitomegainst0", &ufw), Ok(true));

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
    assert_eq!(ensure_bridge_with("orbitomegainst0", &ufw), Ok(false));

    // Removal deletes only our two rules, using `route delete` for the route rule.
    assert_eq!(remove_bridge_with("orbitomegainst0", &ufw), Ok(true));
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
    assert_eq!(remove_bridge_with("orbitomegainst0", &ufw), Ok(false));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn inactive_or_missing_ufw_is_a_clean_noop() {
    let dir = temp_dir("inactive");
    let ufw = fake_ufw(&dir);
    fs::write(dir.join("inactive"), b"").expect("mark inactive");

    assert!(!is_active_with(&ufw));
    assert_eq!(ensure_bridge_with("orbitinst0", &ufw), Ok(false));
    assert!(!dir.join("rules").exists());

    assert!(!is_active_with("/nonexistent/ufw-binary"));
    assert_eq!(
        ensure_bridge_with("orbitinst0", "/nonexistent/ufw-binary"),
        Ok(false)
    );
    assert_eq!(
        remove_bridge_with("orbitinst0", "/nonexistent/ufw-binary"),
        Ok(false)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_invalid_bridge_names() {
    for bad in ["", "bad name", "way-too-long-bridge-name", "br-*", "a/b"] {
        assert!(
            ensure_bridge_with(bad, "/nonexistent/ufw").is_err(),
            "{bad}"
        );
        assert!(
            remove_bridge_with(bad, "/nonexistent/ufw").is_err(),
            "{bad}"
        );
    }
}
