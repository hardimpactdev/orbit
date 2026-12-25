//! The bundle `macos.app_install` leaves where a running `Commander.app` was retired.
//!
//! A shipped Commander (`com.nckrtl.conn`) learns of an update only by re-reading the `Info.plist`
//! at the path it was launched from, and starts the update by opening that same path. Once
//! `Conn.app` replaces it at another path, that running process would never offer the update. The
//! forwarder stands in at the old path and speaks what that process already does:
//!
//! - **Detection.** Its `Info.plist` carries the installed release's `OrbitSourceCommit`, so
//!   Commander shows its update button.
//! - **Click.** Commander opens the path with `--handover-from <pid>` and waits for a copy that
//!   takes its window over. `Conn.app` has another signing identity and cannot, so the forwarder
//!   asks Commander to quit as Cmd+Q would, waits for it to exit, and opens `Conn.app`.
//! - **Pre-warm.** Commander also opens the path by itself, with `--handover-prewarm`. That is no
//!   click: the forwarder exits and nothing happens.
//! - **Restart.** Commander's own fallback, or a Dock item, opens the path with no handover
//!   arguments: the forwarder opens `Conn.app`.
//!
//! It is written only while Commander runs, names itself with its own bundle ID, and is removed by
//! the next install that finds Commander gone.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::Path;

use uuid::Uuid;

/// Bundle ID of the retired app the forwarder stands in for.
pub(crate) const COMMANDER_BUNDLE_ID: &str = "com.nckrtl.conn";
/// Process name of a running Commander.
pub(crate) const COMMANDER_EXECUTABLE: &str = "conn-app";

const FORWARDER_BUNDLE_ID: &str = "dev.hardimpact.conn.commander-forwarder";
const EXECUTABLE: &str = "conn-forwarder";

/// Quits the Commander named by `--handover-from` through AppKit, as the system's own Quit does,
/// and only when that process is a Commander.
const SCRIPT: &str = r#"#!/bin/sh
# Written by Orbit when it replaced Commander.app with Conn.app: opens Conn.app instead.
app="$(dirname "$0")/../../../Conn.app"
from=""
previous=""
for arg in "$@"; do
  [ "$arg" != "--handover-prewarm" ] || exit 0
  [ "$previous" != "--handover-from" ] || from="$arg"
  previous="$arg"
done
if [ -n "$from" ]; then
  case "$from" in *[!0-9]*) exit 1 ;; esac
  /usr/bin/osascript -l JavaScript -e 'function run(argv) {
    ObjC.import("AppKit");
    const app = $.NSRunningApplication.runningApplicationWithProcessIdentifier(Number(argv[0]));
    if (app.isNil() || ObjC.unwrap(app.bundleIdentifier) !== "com.nckrtl.conn") throw new Error("not Commander");
    app.terminate;
  }' "$from" > /dev/null 2>&1 || exit 1
  tries=0
  while kill -0 "$from" 2> /dev/null; do
    [ "$tries" -lt 300 ] || exit 1
    tries=$((tries + 1))
    sleep 0.05
  done
fi
exec /usr/bin/open "$app"
"#;

fn info_plist(source_commit: &str, release_version: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>{EXECUTABLE}</string>
  <key>CFBundleIdentifier</key><string>{FORWARDER_BUNDLE_ID}</string>
  <key>CFBundleName</key><string>Conn</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{release_version}</string>
  <key>LSUIElement</key><true/>
  <key>OrbitSourceCommit</key><string>{source_commit}</string>
</dict>
</plist>
"#
    )
}

/// Writes the forwarder at `path`, which must be free: built beside it, handed to `give_to_user`
/// for its ownership, then renamed into place.
pub(crate) fn write(
    path: &Path,
    source_commit: &str,
    release_version: &str,
    give_to_user: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("forwarder path has no parent"))?;
    let staged = parent.join(format!(".orbit-app-forward-{}", Uuid::new_v4().simple()));
    let written = (|| {
        let macos = staged.join("Contents").join("MacOS");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&macos)?;
        let plist = staged.join("Contents").join("Info.plist");
        fs::write(&plist, info_plist(source_commit, release_version))?;
        let script = macos.join(EXECUTABLE);
        fs::write(&script, SCRIPT)?;
        // Explicit modes: a restrictive daemon umask must not hide it from the user.
        for (entry, mode) in [
            (staged.as_path(), 0o755),
            (&staged.join("Contents"), 0o755),
            (&macos, 0o755),
            (&plist, 0o644),
            (&script, 0o755),
        ] {
            fs::set_permissions(entry, fs::Permissions::from_mode(mode))?;
        }
        give_to_user(&staged)?;
        if fs::symlink_metadata(path).is_ok() {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        fs::rename(&staged, path)
    })();
    if written.is_err() {
        let _ = fs::remove_dir_all(&staged);
    }
    written
}

/// Whether `path` holds a forwarder and nothing else, so it may be removed or ignored.
pub(crate) fn is_forwarder(path: &Path) -> bool {
    let only = |dir: &Path, names: &[&str]| {
        fs::symlink_metadata(dir).is_ok_and(|meta| meta.file_type().is_dir())
            && fs::read_dir(dir).is_ok_and(|entries| {
                let mut found: Vec<_> = entries
                    .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                    .collect();
                found.sort();
                found == names
            })
    };
    let contents = path.join("Contents");
    let plist = contents.join("Info.plist");
    only(path, &["Contents"])
        && only(&contents, &["Info.plist", "MacOS"])
        && only(&contents.join("MacOS"), &[EXECUTABLE])
        && fs::symlink_metadata(&plist).is_ok_and(|meta| meta.is_file() && meta.len() < 4096)
        && fs::read_to_string(&plist)
            .is_ok_and(|text| text.contains(&format!("<string>{FORWARDER_BUNDLE_ID}</string>")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const COMMIT: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn a_forwarder_is_recognized_only_while_it_holds_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("Commander.app");
        write(&path, COMMIT, "0.5.0", |_| Ok(())).unwrap();
        assert!(is_forwarder(&path));
        assert!(
            write(&path, COMMIT, "0.5.0", |_| Ok(())).is_err(),
            "never replaces"
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1, "no staging");
        // What the shipped Commander requires of the bundle at its path: real folders, a regular
        // plist, and a 40-hex commit other than its own.
        for entry in ["", "Contents", "Contents/Info.plist"] {
            assert!(!fs::symlink_metadata(path.join(entry)).unwrap().is_symlink());
        }
        let plist = fs::read_to_string(path.join("Contents/Info.plist")).unwrap();
        assert!(plist.contains(&format!(
            "<key>OrbitSourceCommit</key><string>{COMMIT}</string>"
        )));

        fs::write(path.join("Contents/MacOS/other"), b"x").unwrap();
        assert!(!is_forwarder(&path));
        assert!(!is_forwarder(&tmp.path().join("Gone.app")));
    }

    /// The script with the system tools stubbed: which arguments quit Commander, which open
    /// `Conn.app`, and which do nothing.
    #[test]
    fn the_script_ignores_a_prewarm_and_quits_commander_before_opening_conn() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("log");
        let stub = |name: &str, body: &str| {
            let path = tmp.path().join(name);
            fs::write(
                &path,
                format!("#!/bin/sh\n{body}\n").replace("LOG", log.to_str().unwrap()),
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path.to_str().unwrap().to_owned()
        };
        let open = stub("open", "echo \"open $(basename \"$1\")\" >> LOG");
        // The last argument is the pid; quitting is ending that process.
        let quit = stub(
            "osascript",
            "for pid in \"$@\"; do :; done; echo quit >> LOG; kill \"$pid\"",
        );
        let macos = tmp.path().join("Commander.app/Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        let script = macos.join(EXECUTABLE);
        fs::write(
            &script,
            SCRIPT
                .replace("/usr/bin/osascript", &quit)
                .replace("/usr/bin/open", &open),
        )
        .unwrap();
        let run = |args: &[&str]| {
            let _ = fs::remove_file(&log);
            let status = Command::new("/bin/sh")
                .arg(&script)
                .args(args)
                .status()
                .unwrap();
            (
                status.success(),
                fs::read_to_string(&log).unwrap_or_default(),
            )
        };

        assert_eq!(run(&[]), (true, "open Conn.app\n".to_owned()));
        assert_eq!(
            run(&["--handover-from", "1", "--handover-prewarm"]),
            (true, String::new())
        );
        assert_eq!(
            run(&["--handover-from", "1; true"]),
            (false, String::new()),
            "only a process id"
        );
        // Reaped as it exits, as launchd reaps a real app.
        let mut commander = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let pid = commander.id().to_string();
        let reaper = std::thread::spawn(move || commander.wait());
        assert_eq!(
            run(&["--handover-from", &pid, "--handover-nonce", "ab"]),
            (true, "quit\nopen Conn.app\n".to_owned())
        );
        reaper.join().unwrap().unwrap();
    }
}
