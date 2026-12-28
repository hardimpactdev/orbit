//! Which of the app's bundles may keep the saved state.
//!
//! `Conn.app` and the daily `Conn Dev.app` keep drafts, session and panels in the same files, and
//! each writes its own whole snapshot: with two open, the later save drops what the other one held.
//! macOS lets one app run once, but these have different bundle IDs, so nothing stops a second one.
//! So this launch decides, before it reads or writes any of that state:
//!
//! - **A plain open** (Finder, the Dock, a link) leaves the running app alone. Quitting it would
//!   close its browser pages with whatever was typed into them. This launch shows it, passes on the
//!   link it was opened with, and ends.
//! - **A supervised start** ([`WAIT_FLAG`]) waits, without a window, until no other one runs.
//!
//! An app with a `CONN_GPUI_CONFIG_DIR` of its own has its own drafts and session and takes no part.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::handover::{self, Started};
use crate::update_check;

/// Waits for the state instead of showing its owner: `dev-daily.sh --run` passes it, whose
/// supervisor would otherwise build and start this app over and over.
pub(crate) const WAIT_FLAG: &str = "--wait-for-state";
const CONFIG_DIR: &str = "CONN_GPUI_CONFIG_DIR";
/// How long a launch watches the app it showed: one that was quitting anyway makes way.
const LEAVING_PATIENCE: Duration = Duration::from_secs(1);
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

/// Returns once this process alone may keep the saved state; ends the process when another app
/// keeps it. A binary outside the app's bundles, or one with its own config directory, returns at
/// once.
///
/// Call it on a launch that is no handover, before any state is read.
pub(crate) fn own_the_state() {
    let Some(shared) = default_state_dir() else {
        return;
    };
    let own_dir = std::env::var_os(CONFIG_DIR).is_some_and(|dir| Path::new(&dir) != shared);
    if own_dir || !update_check::runs_from_the_app() {
        return;
    }
    let wait = std::env::args().any(|arg| arg == WAIT_FLAG);
    // Of two apps that start together, the older goes on. Later the apps that started since count
    // too: they saw another owner and may have taken over from it.
    let mut me = handover::identity_of(std::process::id()).filter(|_| !wait);
    let mut noted = None;
    while let Some(owner) = owner_among(&siblings(&shared), me.take()) {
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
        if !gone_within(owner.app, LEAVING_PATIENCE) {
            pass_on_links_and_exit(owner);
        }
    }
}

/// Where the app keeps its state unless [`CONFIG_DIR`] names another folder.
fn default_state_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support/conn-gpui"))
}

/// The running apps that keep their state in `shared`, this process left out.
fn siblings(shared: &Path) -> Vec<Sibling> {
    update_check::BUNDLE_IDS
        .into_iter()
        .flat_map(|id| {
            handover::running_apps(id)
                .into_iter()
                .map(move |app| Sibling { id, app })
        })
        .filter(|sibling| !process_has_its_own_state(sibling.app.pid, shared))
        .collect()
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

/// Which of `running` keeps the state; `None` when this process may. `me` is this process when both
/// it and another app could just have started: then the older of the two goes on, as the other one
/// decides the same way.
pub(crate) fn owner_among(running: &[Sibling], me: Option<Started>) -> Option<Sibling> {
    let age = |app: Started| (app.start_time, app.pid);
    // The oldest is the one the user works in: a younger one of the same bundle is the hidden copy
    // it pre-warmed for an update.
    running
        .iter()
        .copied()
        .filter(|sibling| me.is_none_or(|me| age(sibling.app) < age(me)))
        .min_by_key(|sibling| age(sibling.app))
}

/// Hands the links this app was opened with to `owner`, then ends the process. macOS delivers a
/// link only to a running app, so this runs one without a window or a Dock icon for a moment.
fn pass_on_links_and_exit(owner: Sibling) -> ! {
    if let Some(bundle) = handover::bundle_path(owner.app.pid) {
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

/// Whether `app` ends within `patience`.
fn gone_within(app: Started, patience: Duration) -> bool {
    let deadline = Instant::now() + patience;
    while handover::process_matches(app) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL);
    }
    true
}

#[cfg(test)]
#[cfg(target_os = "macos")]
mod tests {
    use super::*;
    use std::process::Command;

    const CONN: &str = "dev.hardimpact.conn";
    const DAILY: &str = "dev.hardimpact.conn.dev";

    fn sibling(id: &'static str, pid: u32, start_time: u64) -> Sibling {
        Sibling {
            id,
            app: Started { pid, start_time },
        }
    }

    #[test]
    fn a_plain_open_leaves_the_state_to_the_oldest_running_app() {
        let me = Some(Started {
            pid: 30,
            start_time: 300,
        });
        for id in [CONN, DAILY] {
            // The hidden copy an app pre-warmed is younger, whatever its process ID.
            let (warmed, owner) = (sibling(id, 7, 200), sibling(id, 9, 100));
            assert_eq!(owner_among(&[warmed, owner], me), Some(owner), "{id}");
        }
        assert_eq!(owner_among(&[], me), None, "no other app runs");
    }

    /// Conn and Conn Dev reopened together at login: one goes on, whichever looks first.
    #[test]
    fn of_two_apps_that_start_together_the_older_goes_on() {
        let (conn, daily) = (sibling(CONN, 20, 100), sibling(DAILY, 10, 101));
        assert_eq!(owner_among(&[daily], Some(conn.app)), None);
        assert_eq!(owner_among(&[conn], Some(daily.app)), Some(conn));
        // A later look, or a supervised start, counts every app that runs.
        assert_eq!(owner_among(&[daily], None), Some(daily));
    }

    /// A launch asks nothing of the app it yields to: one that stays keeps its pages and the state.
    #[test]
    fn a_running_app_is_only_watched() {
        let mut app = Command::new("/bin/sleep").arg("60").spawn().expect("spawn");
        let running = handover::identity_of(app.id()).expect("its start time");
        assert!(!gone_within(running, Duration::from_millis(200)));
        assert!(handover::process_matches(running), "it lives on");
        app.kill().expect("kill");
        app.wait().expect("reaped");
        assert!(gone_within(running, Duration::from_secs(10)));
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
}
