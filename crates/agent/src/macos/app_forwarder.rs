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
//!   takes its window over. The forwarder opens `Conn.app` with `--update-from <pid>`: only then
//!   does Conn ask that Commander to quit (`commander_transition` in Conn).
//! - **Pre-warm.** Commander also opens the path by itself, with `--handover-prewarm`. That is no
//!   click: the forwarder exits and nothing happens.
//! - **Plain open.** Finder, a Dock item, or Commander's own restart once it exited open the path
//!   with no handover arguments: the forwarder opens `Conn.app` with none, and Conn shows a
//!   Commander that still runs instead of replacing it.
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

/// Opens `Conn.app`, naming the Commander whose update was clicked; nothing for its pre-warm.
const SCRIPT: &str = r#"#!/bin/sh
# Written by Orbit when it replaced Commander.app with Conn.app: opens Conn.app instead.
from=
while [ $# -gt 0 ]; do
  case "$1" in
    --handover-prewarm) exit 0 ;;
    --handover-from) from="${2-}" ;;
  esac
  shift
done
app="$(dirname "$0")/../../../Conn.app"
case "$from" in
  '' | *[!0-9]*) exec /usr/bin/open "$app" ;;
esac
exec /usr/bin/open "$app" --args --update-from "$from"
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

    /// The script with `open` stubbed: a plain open carries no update intent, Commander's click
    /// names the Commander to replace, and a pre-warm does nothing.
    #[test]
    fn the_script_tells_an_update_click_from_a_plain_open() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("log");
        let open = tmp.path().join("open");
        fs::write(
            &open,
            format!(
                "#!/bin/sh\napp=$(basename \"$1\"); shift; echo \"$app\" \"$@\" >> {}\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
        let macos = tmp.path().join("Commander.app/Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        let script = macos.join(EXECUTABLE);
        fs::write(
            &script,
            SCRIPT.replace("/usr/bin/open", open.to_str().unwrap()),
        )
        .unwrap();
        for (args, opened) in [
            (&[][..], "Conn.app\n"),
            (&["conn://thread/a"], "Conn.app\n"),
            (
                &["--handover-from", "41", "--handover-nonce", "ab"],
                "Conn.app --args --update-from 41\n",
            ),
            (&["--handover-from", "4;1"], "Conn.app\n"),
            (&["--handover-from"], "Conn.app\n"),
            (&["--handover-from", "41", "--handover-prewarm"], ""),
        ] {
            let _ = fs::remove_file(&log);
            let status = Command::new("/bin/sh")
                .arg(&script)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(fs::read_to_string(&log).unwrap_or_default(), opened);
        }
    }
}
