//! Starting as `Conn.app` or `Conn Dev.app` where the same app from before the rename still runs.
//!
//! Both keep drafts, session and panels in the same files, and each writes its own whole snapshot:
//! with both open, the later save drops what the other one held. macOS lets one app run once, but
//! the two have different bundle IDs, so nothing stops a second one, and the older app cannot learn
//! about Conn any more. So Conn decides, before it reads or writes any of that state:
//!
//! - **A plain open** (Finder, the Dock, a link, the forwarder left at Commander's path) leaves the
//!   running app alone. Quitting it would close its browser pages with whatever was typed into
//!   them. This launch shows it and ends.
//! - **An update started in Commander** arrives as [`UPDATE_FROM_FLAG`] through that forwarder. Conn
//!   asks Commander to quit, as Cmd+Q does, and waits until its last save is on disk. A Commander
//!   that stays (a dialog holds it, say) keeps the state, as for a plain open.
//!
//! Commander's helpers, which an update restart leaves running, are stopped next
//! ([`conn_panel_browser::commander_helpers`]).

use std::time::{Duration, Instant};

use crate::handover::{self, Started};
use crate::update_check;

/// Followed by the process ID of the Commander whose update was started. The forwarder
/// `macos.app_install` leaves at Commander's path passes it (`app_forwarder.rs` in Orbit's agent).
pub(crate) const UPDATE_FROM_FLAG: &str = "--update-from";
/// How long Commander may take to quit: it stops its browser host and services on the way.
const QUIT_PATIENCE: Duration = Duration::from_secs(20);
/// How long its helpers may take to stop: Chromium closes, and MCP servers get their teardown.
const HELPER_PATIENCE: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(50);

/// Returns once no app from before the rename holds this app's state; ends the process when one
/// keeps it. Bundles that never had another identity return at once.
///
/// Call it on a launch that is no handover, before any state is read.
pub(crate) fn own_the_state() {
    let Some(old_id) = update_check::id_before_the_rename() else {
        return;
    };
    let running = handover::running_apps(old_id);
    let update_from = update_from(std::env::args());
    if !running.is_empty() {
        handover::note(format_args!(
            "old_app_running id={old_id} count={} update_from={update_from:?}",
            running.len()
        ));
    }
    if let Err(owner) = settle(
        &running,
        update_from,
        |app| handover::quit_app(app.pid),
        handover::process_matches,
        QUIT_PATIENCE,
    ) {
        handover::note(format_args!("old_app_keeps_the_state pid={}", owner.pid));
        eprintln!(
            "conn: {old_id} (pid {}) runs and uses the same drafts and session; quit it, then open \
             this app again",
            owner.pid
        );
        handover::activate_app(owner.pid);
        std::process::exit(0);
    }
    conn_panel_browser::commander_helpers::retire(Instant::now() + HELPER_PATIENCE, |line| {
        handover::note(line);
    });
}

/// The process [`UPDATE_FROM_FLAG`] names in `args`.
fn update_from(args: impl IntoIterator<Item = String>) -> Option<u32> {
    let mut args = args.into_iter();
    args.find(|arg| arg == UPDATE_FROM_FLAG)?;
    args.next()?.parse().ok()
}

/// Makes this launch the only writer beside `running`, or names the app that keeps the state.
/// Only an update started in one of them may ask them to quit.
fn settle(
    running: &[Started],
    update_from: Option<u32>,
    quit: impl Fn(&Started),
    runs: impl Fn(Started) -> bool,
    patience: Duration,
) -> Result<(), Started> {
    // The oldest is the one the user works in: a younger one is the hidden copy it pre-warmed for
    // an update of its own.
    let Some(owner) = running.iter().min_by_key(|app| app.start_time) else {
        return Ok(());
    };
    if !running.iter().any(|app| Some(app.pid) == update_from) {
        return Err(*owner);
    }
    ask_to_quit(running, quit, runs, patience)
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

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// Conn opened by itself, directly or through the forwarder (neither passes an argument), while
    /// the release or daily app from before the rename runs with a page open and an unsaved draft.
    #[test]
    fn a_plain_open_leaves_the_running_app_its_page_and_the_state() {
        for old_id in ["com.nckrtl.conn", "com.nckrtl.conn.dev"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let file = dir.path().join("drafts.json");
            let memory = dir.path().join("memory.json");
            let before = drafts(&[("thr-a", "saved before")]);
            std::fs::write(&file, &before).expect("write");
            std::fs::write(&memory, drafts(&[("thr-a", "typed since")])).expect("write");
            // The page and what was typed into it live in this process: it answers while it runs.
            let (app, reap) = commander(&memory, &file, false);

            let opened = args(&["/Applications/Conn.app/Contents/MacOS/conn"]);
            let result = settle(
                &[app],
                update_from(opened),
                |_| panic!("{old_id}: nothing may ask it to quit"),
                handover::process_matches,
                Duration::from_secs(10),
            );
            assert_eq!(result, Err(app), "{old_id}: this launch ends");
            assert!(
                handover::process_matches(app),
                "{old_id}: the page lives on"
            );
            assert_eq!(std::fs::read_to_string(&file).expect("read"), before);

            // It is still the one writer: its own quit saves what it held.
            handover::terminate(app, false);
            reap_when_gone(app, reap);
            assert_eq!(
                saved(&file),
                [("thr-a".to_owned(), "typed since".to_owned())]
            );
        }
    }

    fn reap_when_gone(app: Started, reap: impl FnOnce()) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while handover::process_matches(app) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        reap();
    }

    #[test]
    fn only_an_update_started_in_a_running_app_may_quit_it() {
        let app = |pid, start_time| Started { pid, start_time };
        // The hidden copy a Commander pre-warmed is younger, whatever its process ID.
        let running = [app(7, 200), app(9, 100)];
        for (args, asked) in [
            (args(&["conn"]), false),
            (args(&["conn", "conn://thread/a"]), false),
            (args(&["conn", UPDATE_FROM_FLAG]), false),
            (args(&["conn", UPDATE_FROM_FLAG, "x"]), false),
            (args(&["conn", UPDATE_FROM_FLAG, "8"]), false),
            (args(&["conn", UPDATE_FROM_FLAG, "9"]), true),
        ] {
            let quit = std::cell::Cell::new(0);
            let result = settle(
                &running,
                update_from(args.clone()),
                |_| quit.set(quit.get() + 1),
                |_| quit.get() < running.len(),
                Duration::ZERO,
            );
            assert_eq!(quit.get(), if asked { 2 } else { 0 }, "{args:?}");
            let expected = if asked { Ok(()) } else { Err(app(9, 100)) };
            assert_eq!(result, expected, "{args:?}");
        }
        assert_eq!(
            settle(&[], Some(9), |_| {}, |_| true, Duration::ZERO),
            Ok(()),
            "it quit already"
        );
    }

    /// Commander's update click, with a draft it has not saved yet.
    #[test]
    fn an_update_waits_for_commanders_last_save_and_then_writes_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("drafts.json");
        let memory = dir.path().join("memory.json");
        std::fs::write(&file, drafts(&[])).expect("write");
        std::fs::write(&memory, drafts(&[("thr-a", "unsent in Commander")])).expect("write");

        let (app, reap) = commander(&memory, &file, false);
        assert_eq!(
            settle(
                &[app],
                Some(app.pid),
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
            settle(
                &[app],
                Some(app.pid),
                |app| handover::terminate(*app, false),
                handover::process_matches,
                Duration::from_millis(300),
            ),
            Err(app),
            "this launch ends instead of opening a second writer"
        );
        assert!(handover::process_matches(app));
        reap();
    }

    /// Opt-in, with a real app running: `CONN_TEST_QUIT_BUNDLE_ID` names its bundle ID, and it is
    /// found and quit through AppKit exactly as an update does it.
    #[test]
    fn quits_a_real_running_app() {
        let Ok(bundle_id) = std::env::var("CONN_TEST_QUIT_BUNDLE_ID") else {
            return;
        };
        let apps = handover::running_apps(&bundle_id);
        assert!(!apps.is_empty(), "{bundle_id} runs");
        assert_eq!(
            settle(
                &apps,
                Some(apps[0].pid),
                |app| handover::quit_app(app.pid),
                handover::process_matches,
                Duration::from_secs(10),
            ),
            Ok(())
        );
        assert!(handover::running_apps(&bundle_id).is_empty());
    }
}
