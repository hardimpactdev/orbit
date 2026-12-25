//! Which of the app's bundles may keep the saved state.
//!
//! `Conn.app`, the daily `Conn Dev.app`, and both from before the rename keep drafts, session and
//! panels in the same files, and each writes its own whole snapshot: with two open, the later save
//! drops what the other one held. macOS lets one app run once, but these have different bundle IDs,
//! so nothing stops a second one. So this launch decides, before it reads or writes any of that
//! state:
//!
//! - **A plain open** (Finder, the Dock, a link, the forwarder left at Commander's path) leaves the
//!   running app alone. Quitting it would close its browser pages with whatever was typed into
//!   them. This launch shows it, passes on the link it was opened with, and ends.
//! - **An update started in Commander** arrives as [`UPDATE_FROM_FLAG`] through that forwarder. Conn
//!   asks Commander to quit, as Cmd+Q does, and waits until its last save is on disk. A Commander
//!   that stays (a dialog holds it, say) keeps the state, as for a plain open.
//! - **A supervised start** ([`WAIT_FLAG`]) waits, without a window, until no other one runs.
//!
//! An app with a `CONN_GPUI_CONFIG_DIR` of its own has its own drafts and session and takes no part,
//! with one exception: the release `Conn.app` and `Commander.app` also share the browser profile and
//! the panel service's socket, which that folder does not move. So a release never starts beside a
//! running Commander, wherever either keeps its drafts.
//!
//! The apps from before the rename cannot learn any of this: one opened after Conn still writes
//! beside it.
//!
//! Commander's helpers, which an update restart leaves running, are stopped only once no Commander
//! runs ([`conn_panel_browser::commander_helpers`]): they hold the pages of one that does.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::handover::{self, Started};
use crate::update_check;

/// Followed by the process ID of the Commander whose update was started. The forwarder
/// `macos.app_install` leaves at Commander's path passes it (`app_forwarder.rs` in Orbit's agent).
pub(crate) const UPDATE_FROM_FLAG: &str = "--update-from";
/// Waits for the state instead of showing its owner: `dev-daily.sh --run` passes it, whose
/// supervisor would otherwise build and start this app over and over.
pub(crate) const WAIT_FLAG: &str = "--wait-for-state";
const CONFIG_DIR: &str = "CONN_GPUI_CONFIG_DIR";
/// How long Commander may take to quit: it stops its browser host and services on the way.
const QUIT_PATIENCE: Duration = Duration::from_secs(20);
/// How long a launch watches the app it showed: one that was quitting anyway makes way.
const LEAVING_PATIENCE: Duration = Duration::from_secs(1);
/// How long its helpers may take to stop: Chromium closes, and MCP servers get their teardown.
const HELPER_PATIENCE: Duration = Duration::from_secs(15);
/// How long the link this app was opened with may take to arrive from macOS.
const LINK_PATIENCE: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(50);
const WAIT_POLL: Duration = Duration::from_millis(500);

/// A running app that keeps its state in the same files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sibling {
    /// Its `CFBundleIdentifier`, one of [`update_check::BUNDLE_IDS`].
    pub(crate) id: &'static str,
    pub(crate) app: Started,
}

/// What a launch does beside the apps that run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// No other one has the state: go on.
    Own,
    /// Ask these to quit: an update was started in them.
    Quit(Vec<Sibling>),
    /// This one keeps the state.
    Yield(Sibling),
}

/// Returns once this process alone may keep the saved state; ends the process when another app
/// keeps it. A binary outside the app's bundles, or a development one with its own config directory,
/// returns at once.
///
/// Call it on a launch that is no handover, before any state is read.
pub(crate) fn own_the_state() {
    let Some(shared) = default_state_dir() else {
        return;
    };
    let own_dir = std::env::var_os(CONFIG_DIR).is_some_and(|dir| Path::new(&dir) != shared);
    let release = conn_web::AppChannel::for_build() == conn_web::AppChannel::Release;
    if !update_check::runs_from_the_app() || own_dir && !release {
        return;
    }
    let wait = std::env::args().any(|arg| arg == WAIT_FLAG);
    let update_from = update_from(std::env::args());
    // Of two apps that start together, the older goes on. Later the apps that started since count
    // too: they saw another owner and may have taken over from it.
    let mut me = handover::identity_of(std::process::id()).filter(|_| !wait);
    let mut noted = None;
    loop {
        let running = siblings(release, |pid| {
            own_dir || process_has_its_own_state(pid, &shared)
        });
        let owner = match open_beside(&running, me.take(), update_from, retire_helpers) {
            Step::Own => return,
            Step::Quit(apps) => {
                handover::note(format_args!("update_from pids={:?}", pids(&apps)));
                let quit = |app: &Sibling| handover::quit_app(app.app.pid);
                match ask_to_quit(&apps, quit, handover::process_matches, QUIT_PATIENCE) {
                    Ok(()) => continue,
                    Err(stays) => stays,
                }
            }
            Step::Yield(owner) => owner,
        };
        if noted != Some(owner) {
            noted = Some(owner);
            handover::note(format_args!(
                "state_owned_by id={} pid={} wait={wait}",
                owner.id, owner.app.pid
            ));
            let then = if wait {
                "this app starts once it quits"
            } else {
                "quit it, then open this app again"
            };
            eprintln!(
                "conn: {} (pid {}) runs and uses the same files; {then}",
                owner.id, owner.app.pid
            );
        }
        if wait {
            std::thread::sleep(WAIT_POLL);
            continue;
        }
        handover::activate_app(owner.app.pid);
        let left = ask_to_quit(
            &[owner],
            |_| {},
            handover::process_matches,
            LEAVING_PATIENCE,
        );
        if left.is_err() {
            pass_on_links_and_exit(owner);
        }
    }
}

fn retire_helpers() {
    conn_panel_browser::commander_helpers::retire(Instant::now() + HELPER_PATIENCE, |line| {
        handover::note(line);
    });
}

/// [`step`], and `retire_helpers` when it is [`Step::Own`]: only then does no Commander use them.
fn open_beside(
    running: &[Sibling],
    me: Option<Started>,
    update_from: Option<u32>,
    retire_helpers: impl FnOnce(),
) -> Step {
    let step = step(running, me, update_from);
    if step == Step::Own {
        retire_helpers();
    }
    step
}

/// Where the app keeps its state unless [`CONFIG_DIR`] names another folder.
fn default_state_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support/conn-gpui"))
}

/// The running apps this one may not run beside, this process left out: those that keep their state
/// in the same files, so not `apart`, and for a `release` every Commander.
fn siblings(release: bool, apart: impl Fn(u32) -> bool) -> Vec<Sibling> {
    update_check::BUNDLE_IDS
        .into_iter()
        .flat_map(|id| {
            handover::running_apps(id)
                .into_iter()
                .map(move |app| Sibling { id, app })
        })
        .filter(|sibling| in_the_way(*sibling, release, &apart))
        .collect()
}

/// Whether [`siblings`] counts `sibling`.
fn in_the_way(sibling: Sibling, release: bool, apart: impl Fn(u32) -> bool) -> bool {
    release && sibling.id == update_check::COMMANDER_BUNDLE.1 || !apart(sibling.app.pid)
}

/// Whether the process `pid` was started with a [`CONFIG_DIR`] other than `shared`. One whose
/// environment cannot be read counts as sharing.
fn process_has_its_own_state(pid: u32, shared: &Path) -> bool {
    std::process::Command::new("/bin/ps")
        .args(["-E", "-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|ps| names_its_own_state(&String::from_utf8_lossy(&ps.stdout), shared))
}

/// [`process_has_its_own_state`] by its command line and environment, as `ps -E` prints them.
fn names_its_own_state(environment: &str, shared: &Path) -> bool {
    environment
        .split_once(&format!(" {CONFIG_DIR}="))
        .is_some_and(|(_, dir)| !dir.starts_with(&*shared.to_string_lossy()))
}

/// The process [`UPDATE_FROM_FLAG`] names in `args`.
fn update_from(args: impl IntoIterator<Item = String>) -> Option<u32> {
    let mut args = args.into_iter();
    args.find(|arg| arg == UPDATE_FROM_FLAG)?;
    args.next()?.parse().ok()
}

/// What to do beside `running`. `me` is this process when both it and another current app could
/// just have started: then the older of the two goes on, as the other one decides the same way.
/// Only an update started in a running app may ask it to quit, and only when that leaves no other.
pub(crate) fn step(running: &[Sibling], me: Option<Started>, update_from: Option<u32>) -> Step {
    let age = |app: Started| (app.start_time, app.pid);
    let owners = || {
        running.iter().copied().filter(|sibling| {
            update_check::is_from_before_the_rename(sibling.id)
                || me.is_none_or(|me| age(sibling.app) < age(me))
        })
    };
    // The oldest is the one the user works in: a younger one of the same bundle is the hidden copy
    // it pre-warmed for an update.
    let Some(oldest) = owners().min_by_key(|sibling| age(sibling.app)) else {
        return Step::Own;
    };
    let Some(updating) = owners().find(|sibling| Some(sibling.app.pid) == update_from) else {
        return Step::Yield(oldest);
    };
    if owners().any(|sibling| sibling.id != updating.id) {
        return Step::Yield(updating);
    }
    Step::Quit(owners().collect())
}

fn pids(apps: &[Sibling]) -> Vec<u32> {
    apps.iter().map(|sibling| sibling.app.pid).collect()
}

/// Hands the links this app was opened with to `owner`, then ends the process. macOS delivers a
/// link only to a running app, so this runs one without a window or a Dock icon for a moment. An
/// app from before the rename gets none: its path may hold the forwarder, which opens this app.
fn pass_on_links_and_exit(owner: Sibling) -> ! {
    let bundle = handover::bundle_path(owner.app.pid)
        .filter(|_| !update_check::is_from_before_the_rename(owner.id));
    if let Some(bundle) = bundle {
        let links = Rc::new(RefCell::new(std::env::args().skip(1).collect::<Vec<_>>()));
        let arrived = links.clone();
        let app = gpui_kit::application().with_windowing(gpui_kit::WindowingRequest::Headless);
        app.on_open_urls(move |urls| arrived.borrow_mut().extend(urls));
        app.run(move |cx| {
            cx.spawn(async move |cx| {
                cx.background_executor().timer(LINK_PATIENCE).await;
                links
                    .borrow_mut()
                    .retain(|link| conn_desktop::control::parse_deep_link(link).is_some());
                if !links.borrow().is_empty() {
                    let opened = std::process::Command::new("/usr/bin/open")
                        .arg("-a")
                        .arg(&bundle)
                        .args(&*links.borrow())
                        .status();
                    handover::note(format_args!(
                        "links_passed_on count={} ok={}",
                        links.borrow().len(),
                        opened.is_ok_and(|status| status.success())
                    ));
                }
                std::process::exit(0);
            })
            .detach();
        });
    }
    std::process::exit(0);
}

/// Asks every one of `apps` to quit and waits until none runs. The first that still runs after
/// `patience` is the error.
fn ask_to_quit(
    apps: &[Sibling],
    quit: impl Fn(&Sibling),
    runs: impl Fn(Started) -> bool,
    patience: Duration,
) -> Result<(), Sibling> {
    apps.iter().for_each(quit);
    let deadline = Instant::now() + patience;
    loop {
        let Some(running) = apps.iter().copied().find(|sibling| runs(sibling.app)) else {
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

    const CONN: &str = "dev.hardimpact.conn";
    const DAILY: &str = "dev.hardimpact.conn.dev";
    const COMMANDER: &str = "com.nckrtl.conn";
    const OLD_DAILY: &str = "com.nckrtl.conn.dev";

    /// Any of the bundles opened by itself, directly or through the forwarder (neither passes an
    /// argument), while another runs with a page open and an unsaved draft.
    #[test]
    fn a_plain_open_leaves_the_running_app_its_page_and_the_state() {
        for id in [CONN, DAILY, COMMANDER, OLD_DAILY] {
            let dir = tempfile::tempdir().expect("tempdir");
            let file = dir.path().join("drafts.json");
            let memory = dir.path().join("memory.json");
            let before = drafts(&[("thr-a", "saved before")]);
            std::fs::write(&file, &before).expect("write");
            std::fs::write(&memory, drafts(&[("thr-a", "typed since")])).expect("write");
            // The page and what was typed into it live in this process: it answers while it runs.
            let (app, reap) = commander(&memory, &file, false);

            let me = handover::identity_of(std::process::id()).map(|me| Started {
                start_time: app.start_time + 1,
                ..me
            });
            let opened = args(&["/Applications/Conn.app/Contents/MacOS/conn"]);
            let owner = Sibling { id, app };
            assert_eq!(
                step(&[owner], me, update_from(opened)),
                Step::Yield(owner),
                "{id}: this launch ends and asks nothing of it"
            );
            assert!(handover::process_matches(app), "{id}: the page lives on");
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

    fn sibling(id: &'static str, pid: u32, start_time: u64) -> Sibling {
        Sibling {
            id,
            app: Started { pid, start_time },
        }
    }

    #[test]
    fn only_an_update_started_in_a_running_app_may_quit_it() {
        // The hidden copy a Commander pre-warmed is younger, whatever its process ID.
        let (warmed, owner) = (sibling(COMMANDER, 7, 200), sibling(COMMANDER, 9, 100));
        let daily = sibling(DAILY, 5, 50);
        for (args, asked) in [
            (args(&["conn"]), false),
            (args(&["conn", "conn://thread/a"]), false),
            (args(&["conn", UPDATE_FROM_FLAG]), false),
            (args(&["conn", UPDATE_FROM_FLAG, "x"]), false),
            (args(&["conn", UPDATE_FROM_FLAG, "8"]), false),
            (args(&["conn", UPDATE_FROM_FLAG, "9"]), true),
        ] {
            let from = update_from(args.clone());
            let expected = if asked {
                Step::Quit(vec![warmed, owner])
            } else {
                Step::Yield(owner)
            };
            assert_eq!(step(&[warmed, owner], None, from), expected, "{args:?}");
        }
        assert_eq!(step(&[], None, Some(9)), Step::Own, "it quit already");
        assert_eq!(
            step(&[warmed, owner, daily], None, Some(9)),
            Step::Yield(owner),
            "quitting Commander would not make room beside the daily app"
        );
    }

    /// Conn and Conn Dev reopened together at login: one goes on, whichever looks first.
    #[test]
    fn of_two_apps_that_start_together_the_older_goes_on() {
        let (conn, daily) = (sibling(CONN, 20, 100), sibling(DAILY, 10, 101));
        assert_eq!(step(&[daily], Some(conn.app), None), Step::Own);
        assert_eq!(step(&[conn], Some(daily.app), None), Step::Yield(conn));
        // A later look, or a supervised start, counts every app that runs.
        assert_eq!(step(&[daily], None, None), Step::Yield(daily));
        // An app from before the rename never looks, so it always keeps the state.
        let commander = sibling(COMMANDER, 30, 300);
        assert_eq!(
            step(&[commander], Some(conn.app), None),
            Step::Yield(commander)
        );
    }

    #[test]
    fn an_app_with_its_own_config_dir_shares_nothing() {
        let shared = Path::new("/Users/a/Library/Application Support/conn-gpui");
        for (environment, own) in [
            ("conn --keep HOME=/Users/a", false),
            (
                "conn HOME=/Users/a CONN_GPUI_CONFIG_DIR=/tmp/x TERM=dumb",
                true,
            ),
            (
                "conn CONN_GPUI_CONFIG_DIR=/Users/a/Library/Application Support/conn-gpui A=b",
                false,
            ),
            ("", false),
        ] {
            assert_eq!(
                names_its_own_state(environment, shared),
                own,
                "{environment}"
            );
        }
    }

    /// Conn opened by itself while a Commander with its own config directory runs, whose helper holds
    /// an open page: a release leaves both alone, and stops the helper once that Commander is gone.
    #[test]
    fn a_commander_with_its_own_config_dir_keeps_its_helpers() {
        let mut helper = Command::new("/bin/sleep").arg("60").spawn().expect("spawn");
        let helper_id = handover::identity_of(helper.id()).expect("its start time");
        let stop = || {
            handover::terminate(helper_id, false);
        };
        let shared = Path::new("/Users/a/Library/Application Support/conn-gpui");
        let apart = |_| names_its_own_state("conn-app CONN_GPUI_CONFIG_DIR=/tmp/x A=b", shared);
        let running = |running: &[Sibling], release| -> Vec<Sibling> {
            let counts = |sibling: &Sibling| in_the_way(*sibling, release, apart);
            running.iter().copied().filter(counts).collect()
        };
        let me = Some(Started {
            pid: 30,
            start_time: 300,
        });

        let commander = sibling(COMMANDER, 9, 100);
        let beside = running(&[commander, sibling(CONN, 10, 110)], true);
        assert_eq!(beside, [commander], "another app's own drafts are its own");
        assert_eq!(
            open_beside(&beside, me, None, stop),
            Step::Yield(commander),
            "this launch ends"
        );
        assert!(handover::process_matches(helper_id), "the page lives on");
        // A development build has its own profile and socket, and no use for these helpers.
        assert_eq!(running(&[commander], false), []);

        assert_eq!(open_beside(&running(&[], true), me, None, stop), Step::Own);
        let status = helper.wait().expect("wait");
        assert!(!status.success(), "stopped once Commander is gone");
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
            ask_to_quit(
                &[Sibling { id: COMMANDER, app }],
                |sibling| handover::terminate(sibling.app, false),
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
                &[Sibling { id: COMMANDER, app }],
                |sibling| handover::terminate(sibling.app, false),
                handover::process_matches,
                Duration::from_millis(300),
            ),
            Err(Sibling { id: COMMANDER, app }),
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
        let apps: Vec<_> = handover::running_apps(&bundle_id)
            .into_iter()
            .map(|app| Sibling { id: COMMANDER, app })
            .collect();
        assert!(!apps.is_empty(), "{bundle_id} runs");
        assert_eq!(
            ask_to_quit(
                &apps,
                |sibling| handover::quit_app(sibling.app.pid),
                handover::process_matches,
                Duration::from_secs(10),
            ),
            Ok(())
        );
        assert!(handover::running_apps(&bundle_id).is_empty());
    }
}
