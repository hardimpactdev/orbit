//! Starting as `Conn.app` where a Commander from before the rename still runs or just ran.
//!
//! Both apps keep drafts, session and panels in the same files, and each writes its own whole
//! snapshot: with both open, the later save drops what the other one held. macOS lets one app run
//! once, but the two have different bundle IDs, so nothing stops a second one. Commander cannot
//! learn about Conn any more, so Conn makes room for itself, before it reads or writes any of that
//! state: it asks Commander to quit, as Cmd+Q does, and waits until its last save is on disk. A
//! Commander that stays (a dialog holds it, say) keeps the state, and this launch shows it and
//! ends.
//!
//! Commander's helpers, which an update restart leaves running, are stopped next
//! ([`conn_panel_browser::commander_helpers`]).

use std::time::{Duration, Instant};

use crate::handover::{self, Started};

/// `CFBundleIdentifier` of the release app before the rename.
const COMMANDER_BUNDLE_ID: &str = "com.nckrtl.conn";
/// How long Commander may take to quit: it stops its browser host and services on the way.
const QUIT_PATIENCE: Duration = Duration::from_secs(20);
/// How long its helpers may take to stop: Chromium closes, and MCP servers get their teardown.
const HELPER_PATIENCE: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(50);

/// Returns once this process alone owns the app's state; ends the process when a Commander keeps
/// it. Only the release app shares Commander's place, so any other build returns at once.
///
/// Call it on a launch that is no handover, before any state is read.
pub(crate) fn own_the_state() {
    if !crate::update_check::runs_as_release() {
        return;
    }
    let commanders = handover::running_apps(COMMANDER_BUNDLE_ID);
    if !commanders.is_empty() {
        handover::note(format_args!("commander_running count={}", commanders.len()));
    }
    if let Err(stays) = ask_to_quit(
        &commanders,
        |app| handover::quit_app(app.pid),
        handover::process_matches,
        QUIT_PATIENCE,
    ) {
        handover::note(format_args!("commander_stays pid={}", stays.pid));
        handover::activate_app(stays.pid);
        std::process::exit(0);
    }
    conn_panel_browser::commander_helpers::retire(Instant::now() + HELPER_PATIENCE, |line| {
        handover::note(line);
    });
}

/// Asks every one of `apps` to quit and waits until none runs. The first that still runs after
/// `patience` is the error.
fn ask_to_quit(
    apps: &[Started],
    quit: impl Fn(&Started),
    runs: impl Fn(Started) -> bool,
    patience: Duration,
) -> Result<(), Started> {
    apps.iter().for_each(quit);
    let deadline = Instant::now() + patience;
    loop {
        let Some(running) = apps.iter().copied().find(|app| runs(*app)) else {
            return Ok(());
        };
        if Instant::now() >= deadline {
            return Err(running);
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
#[cfg(target_os = "macos")]
mod tests {
    use super::*;
    use crate::drafts::load_saved_drafts;
    use std::path::Path;
    use std::process::Command;

    /// A process that holds `memory` as its unsaved drafts and, asked to quit, saves them over
    /// `file` as Commander does; with `stays` it ignores the request.
    fn commander(memory: &Path, file: &Path, stays: bool) -> (Started, impl FnOnce()) {
        let on_term = if stays {
            ""
        } else {
            "sleep 0.2; cp \"$1\" \"$2\"; exit 0"
        };
        let ready = file.with_extension("ready");
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "trap '{on_term}' TERM; : > \"$3\"; while :; do sleep 0.02; done"
            ))
            .arg("commander")
            .args([memory, file, &ready])
            .spawn()
            .expect("spawn");
        while !ready.exists() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let app = handover::identity_of(child.id()).expect("its start time");
        // Reaped as it exits, as launchd does for an app.
        let (kill, killed) = std::sync::mpsc::channel::<()>();
        let reaper = std::thread::spawn(move || {
            loop {
                if child.try_wait().expect("wait").is_some() {
                    return;
                }
                if killed.recv_timeout(Duration::from_millis(5)).is_ok() {
                    child.kill().expect("kill");
                }
            }
        });
        (app, move || {
            let _ = kill.send(());
            reaper.join().expect("reaper");
        })
    }

    fn drafts(threads: &[(&str, &str)]) -> String {
        let threads: Vec<_> = threads
            .iter()
            .map(|(id, text)| serde_json::json!([id, {"text": text, "attachments": []}]))
            .collect();
        serde_json::json!({"version": 1, "drafts": [], "slots": [], "threads": threads}).to_string()
    }

    fn saved(file: &Path) -> Vec<(String, String)> {
        let mut saved = load_saved_drafts(file).expect("drafts file");
        saved
            .take_threads()
            .into_iter()
            .map(|(id, content)| (id, content.text))
            .collect()
    }

    /// Conn opened by itself, with Commander running and holding a draft it has not saved yet.
    #[test]
    fn an_ordinary_launch_waits_for_commanders_last_save_and_then_writes_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("drafts.json");
        let memory = dir.path().join("memory.json");
        std::fs::write(&file, drafts(&[])).expect("write");
        std::fs::write(&memory, drafts(&[("thr-a", "unsent in Commander")])).expect("write");

        let (app, reap) = commander(&memory, &file, false);
        assert_eq!(
            ask_to_quit(
                &[app],
                |app| handover::terminate(*app, false),
                handover::process_matches,
                Duration::from_secs(10),
            ),
            Ok(())
        );
        assert!(!handover::process_matches(app), "one writer is left");
        // What Conn loads now has the draft, so its first save keeps it.
        let mut state = saved(&file);
        assert_eq!(
            state,
            [("thr-a".to_owned(), "unsent in Commander".to_owned())]
        );
        state.push(("thr-b".to_owned(), "typed in Conn".to_owned()));
        let state: Vec<_> = state
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        std::fs::write(&file, drafts(&state)).expect("save");
        reap();
        assert_eq!(saved(&file).len(), 2, "nothing writes after it");
    }

    #[test]
    fn a_commander_that_stays_keeps_the_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("drafts.json");
        let (app, reap) = commander(&file, &file, true);
        assert_eq!(
            ask_to_quit(
                &[app],
                |app| handover::terminate(*app, false),
                handover::process_matches,
                Duration::from_millis(300),
            ),
            Err(app),
            "this launch ends instead of opening a second writer"
        );
        assert!(handover::process_matches(app));
        reap();
        assert_eq!(
            ask_to_quit(&[], |_| {}, handover::process_matches, Duration::ZERO),
            Ok(())
        );
    }

    /// Opt-in, with a real app running: `CONN_TEST_QUIT_BUNDLE_ID` names its bundle ID, and it is
    /// found and quit through AppKit exactly as a launch does it.
    #[test]
    fn quits_a_real_running_app() {
        let Ok(bundle_id) = std::env::var("CONN_TEST_QUIT_BUNDLE_ID") else {
            return;
        };
        let apps = handover::running_apps(&bundle_id);
        assert!(!apps.is_empty(), "{bundle_id} runs");
        assert_eq!(
            ask_to_quit(
                &apps,
                |app| handover::quit_app(app.pid),
                handover::process_matches,
                Duration::from_secs(10),
            ),
            Ok(())
        );
        assert!(handover::running_apps(&bundle_id).is_empty());
    }
}
