//! The watcher against real files in a temporary home.

use std::time::Duration;

use super::*;

/// Writes `contents` to a temporary name beside `path`, then renames it over `path`.
pub(crate) fn replace_atomically(path: &Path, contents: &[u8]) {
    let tmp = path.with_extension("tmp-write");
    std::fs::write(&tmp, contents).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

/// Waits until the snapshot satisfies `want`.
pub(crate) async fn until(
    rx: &mut watch::Receiver<Snapshot>,
    what: &str,
    want: impl Fn(&Snapshot) -> bool,
) {
    let ok = tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| want(s)))
        .await
        .is_ok_and(|r| r.is_ok());
    assert!(
        ok,
        "the snapshot never showed {what}: {}",
        rx.borrow().describe()
    );
}

fn key_text(byte: u8) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([byte; 32])
}

#[tokio::test(flavor = "current_thread")]
async fn files_reload_after_atomic_replacement_without_a_restart() {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path());
    let (mut rx, _guard) = spawn(paths.clone()).unwrap();
    assert!(
        rx.borrow().trust().is_none(),
        "no files: nothing is trusted"
    );
    assert!(!rx.borrow().enabled(), "no config.json: off");

    replace_atomically(&paths.hub_key, key_text(1).as_bytes());
    replace_atomically(&paths.instance, br#"{"instance_id": 263}"#);
    until(&mut rx, "the first key", |s| {
        s.trust()
            == Some(Trust {
                hub_key: [1; 32],
                instance_id: 263,
            })
    })
    .await;

    // Orbit Agent rotates both files.
    replace_atomically(&paths.hub_key, key_text(2).as_bytes());
    replace_atomically(&paths.instance, br#"{"instance_id": 264}"#);
    until(&mut rx, "the rotated key and instance", |s| {
        s.trust()
            == Some(Trust {
                hub_key: [2; 32],
                instance_id: 264,
            })
    })
    .await;

    // An invalid key, then a missing one: nothing is trusted.
    replace_atomically(&paths.hub_key, b"not a key");
    until(&mut rx, "the invalid key", |s| {
        s.trust().is_none() && s.hub_key.is_err()
    })
    .await;
    replace_atomically(&paths.hub_key, key_text(3).as_bytes());
    until(&mut rx, "the third key", |s| s.trust().is_some()).await;
    std::fs::remove_file(&paths.hub_key).unwrap();
    until(&mut rx, "the missing key", |s| s.trust().is_none()).await;

    // An invalid instance file.
    replace_atomically(&paths.hub_key, key_text(3).as_bytes());
    replace_atomically(&paths.instance, b"{}");
    until(&mut rx, "the invalid instance", |s| {
        s.instance.is_err() && s.hub_key.is_ok()
    })
    .await;

    // config.json turns the view on and off, and may name another socket.
    replace_atomically(
        &paths.screen,
        br#"{"enabled": true, "socket_path": "/tmp/x.sock"}"#,
    );
    until(&mut rx, "the view on", |s| {
        s.enabled() && s.socket() == Path::new("/tmp/x.sock")
    })
    .await;
    std::fs::write(&paths.screen, br#"{"enabled": false}"#).unwrap();
    until(&mut rx, "the view off", |s| {
        !s.enabled() && s.socket() == paths.default_socket
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn the_folders_are_created_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path());
    let (_rx, _guard) = spawn(paths.clone()).unwrap();
    for dir in paths.watched_dirs() {
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{}", dir.display());
    }
}
