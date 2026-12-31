//! Click-only invisible handover to an updated bundle (macOS).
//!
//! When the user clicks "Update ready", the outgoing app writes `offer.json` (its own verified
//! pid and start time, its CEF host's incarnation, a random handover nonce and the pages it
//! hands over) and launches the updated bundle behind its own window (`/usr/bin/open -n -g`).
//! The new copy opens a concealed window at the same frame and loads as a quiet guest: no
//! control socket, outbox, agent panel requests, preview hosting, state writes, and no
//! Chromium of its own. It connects read-only to the outgoing app's CEF host and observes the
//! visible pages, so they paint live; READY waits for a rendered observer frame (or, when the
//! host or its CEF version does not match, goes without one: this copy then starts its own
//! browser once the old process exits). The outgoing app verifies the new copy's pid and start
//! time, writes its last state, refreshes `offer.json`, starts queueing keystrokes, freezes and
//! seals its pages' input, drains its agent calls (refusing new ones, waiting for each admitted
//! one's reply), detaches its preview tabs without closing a record, and sends GO with the live
//! delta, the final pages and each preview tab's exact record. The new copy applies it,
//! shows its window in front, promotes the pages under the commit lock and says DONE; the
//! outgoing app stops queueing and says it is quiesced; the new copy closes the shared input
//! queue, replays it, and wins `outcome.json` (see [`cutover`]). Only once the old process has
//! exited does the new copy start what one process at a time may hold: the control socket, the
//! outbox, agent panels, the web-panel service and its finalized pages.
//!
//! Every window of the app changes over at the same GO, under the same commit. The offer names the
//! panel windows ([`GroupWindows`]); the new copy opens a concealed window for each, under its
//! counterpart, and READY waits for the visible page of all of them. GO names them again, as they
//! are then, and wins. All pages change over or none: a page that cannot be promoted refuses the
//! commit before DONE, and the outgoing app takes every page back. GO names the bound Orbit profile
//! and the pages of every profile, each by its owner key; the new copy sets that profile first.
//!
//! Keys for the pages have one way through, whichever copy they are typed into
//! ([`conn_panel_browser::handover_queue`]): from the first captured one they are queued, and the
//! queue ends only when the copy that ends up with the pages has delivered it.
//!
//! The two processes talk through files in a private folder in the user's temporary directory:
//! `conn-handover-<outgoing pid>-<nonce>`, mode `0700`, owned by this user and never a symlink.
//! Every message is written whole (`0600` temporary file, then a rename); `outcome.json` is
//! published once with a hard link. Three `flock` files replace process ids, which can be
//! reused:
//! - [`OUTGOING_LOCK`] is held by the outgoing app until it exits (the system lets go of it even
//!   on `SIGKILL`), so the new copy knows exactly when the old one is gone.
//! - [`INCOMING_LOCK`] is held by the new copy from STARTED until it exits.
//! - [`cutover::COMMIT_LOCK`] orders the commit and the cutover, always taken before the input
//!   queue's lock.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use conn_state::thread_tabs::Destination;
use conn_state::{WindowGroupId, WindowGroups, WindowPanelId};

use crate::panels::addons::{OrbitRoute, PanelAddon, PanelAddonManifest};

use crate::session_state::{FocusedSurface, SavedReadingPosition, SavedSelection, SessionState};

pub(crate) mod cutover;
pub(crate) mod prewarm;
mod trace;
pub(crate) use trace::{install_cef_host_diagnostics, install_panel_service_diagnostics, note};

/// How long the outgoing app waits for the new copy to say READY.
pub(crate) const READY_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the new copy waits for its restored thread before it says READY anyway.
pub(crate) const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the outgoing app waits, once sealed, for its admitted agent calls to reply before GO;
/// past it the handover is called off and calls are admitted again.
pub(crate) const AGENT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the outgoing app waits for DONE after GO (the new copy only applies the delta).
pub(crate) const DONE_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the new copy waits to become the active app before it commits.
pub(crate) const ACTIVATION_WAIT: Duration = Duration::from_millis(300);
/// How long a cancelled new copy gets to quit on its own before it is ended.
pub(crate) const CANCEL_GRACE: Duration = Duration::from_millis(500);
/// How long promoted pages wait for a surface to claim them once the exclusive start ran;
/// pages none claimed (a tab closed meanwhile) are released then.
pub(crate) const VIEW_CLAIM_TIMEOUT: Duration = Duration::from_secs(10);
/// The message poll.
pub(crate) const POLL: Duration = Duration::from_millis(15);

/// The outgoing app's process id.
const FROM_FLAG: &str = "--handover-from";
/// Random hex in the channel folder's name, so it cannot be predicted.
const NONCE_FLAG: &str = "--handover-nonce";
/// The outgoing window's number, which the new window orders under.
const BELOW_FLAG: &str = "--handover-below";
/// The outgoing window's AppKit frame: `x,y,width,height` in points, bottom-left origin.
const FRAME_FLAG: &str = "--handover-frame";
/// A background pre-warm: the new copy runs as an accessory app (no Dock icon, never active)
/// and waits, concealed, for GO. It takes no value.
const PREWARM_FLAG: &str = "--handover-prewarm";
const FLAG_PREFIX: &str = "--handover-";

/// The new copy started: [`Started`].
pub(crate) const STARTED: &str = "started.json";
/// The new copy loaded and shows under the old window: [`Pid`].
pub(crate) const READY: &str = "ready.json";
/// The outgoing app handed over: [`Go`].
pub(crate) const GO: &str = "go.json";
/// The new copy took over: [`Pid`].
pub(crate) const DONE: &str = "done.json";
/// Held by the outgoing app until it exits.
pub(crate) const OUTGOING_LOCK: &str = "outgoing.lock";
/// Held by the new copy from STARTED until it exits.
pub(crate) const INCOMING_LOCK: &str = "incoming.lock";

/// An AppKit window frame (`NSWindow.frame`): points, bottom-left origin.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Frame {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

impl Frame {
    /// A frame with a finite origin and a finite, positive size.
    pub(crate) fn new(x: f64, y: f64, width: f64, height: f64) -> Option<Self> {
        let valid = x.is_finite()
            && y.is_finite()
            && width.is_finite()
            && height.is_finite()
            && width > 0.0
            && height > 0.0;
        valid.then_some(Self {
            x,
            y,
            width,
            height,
        })
    }

    fn parse(raw: &str) -> Option<Self> {
        let mut parts = raw.split(',').map(|part| part.trim().parse::<f64>().ok());
        let frame = Self::new(
            parts.next()??,
            parts.next()??,
            parts.next()??,
            parts.next()??,
        )?;
        parts.next().is_none().then_some(frame)
    }

    /// The flag value; `f64`'s `Display` round-trips exactly.
    fn to_arg(self) -> String {
        format!("{},{},{},{}", self.x, self.y, self.width, self.height)
    }
}

/// A process id message (`ready.json`, `done.json`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pid {
    pub(crate) pid: u32,
}

/// What the new copy's Observer of the outgoing app's CEF host came to before READY.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ObserverReport {
    /// It connected to the host and painted a rendered frame of the visible page.
    Painted,
    /// It connected to the host (same host, same CEF version), and no page was visible.
    NoVisiblePage,
    /// It connected but no rendered frame came in time.
    NoFrame,
    /// It could not observe: no host, another host or another CEF version, or no offer.
    Unavailable,
}

/// `ready.json`: the new copy's process id and, from copies that know it, its Observer report.
/// An older outgoing app reads it as a [`Pid`]; a newer one reads an older copy's READY with no
/// report, which idle auto-reload treats as unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Ready {
    pub(crate) pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) observer: Option<ObserverReport>,
    /// Whether [`ObserverReport::Unavailable`] means the outgoing app offered no CEF host at all:
    /// `Some(true)` only when a valid offer had no host, `Some(false)` on every other path (no
    /// offer, a host it could not observe, or a host it did), `None` from a copy too old to say.
    /// The report itself stays [`ObserverReport::Unavailable`], so older outgoing apps read the
    /// same READY as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) observer_no_host: Option<bool>,
    /// Whether [`ObserverReport::Unavailable`] means that the running CEF host is of another
    /// version than this copy's, so its pages can only load again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) observer_other_build: Option<bool>,
}

impl Ready {
    /// Why this copy cannot take over `pages` pages, when it said so.
    pub(crate) fn leaves_behind(&self, pages: usize) -> Option<LeftBehind> {
        if pages == 0 {
            return None;
        }
        if self.observer_other_build == Some(true) {
            return Some(LeftBehind::OtherBrowser);
        }
        (self.observer == Some(ObserverReport::Unavailable)).then_some(LeftBehind::NotConnected)
    }
}

/// Why the new copy cannot take over the live pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeftBehind {
    /// It brings another browser version, which cannot hold them: it never can.
    OtherBrowser,
    /// It is not connected to the browser host. Another one may be.
    NotConnected,
}

/// A process's OS-verified identity: its id and start time, which tell it apart from a later
/// process that reuses the id. `started.json` is the new copy's, written by it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Started {
    pub(crate) pid: u32,
    /// Microseconds since the epoch; 0 when unknown (then it is never signalled).
    pub(crate) start_time: u64,
}

/// A panel window of the outgoing app: the new copy's window of the same group takes its place.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct GroupWindow {
    pub(crate) group: WindowGroupId,
    /// Its window number, which the new window orders under.
    pub(crate) below: i64,
    pub(crate) frame: Frame,
}

/// The Orbit profile the outgoing app has bound. The new copy sets it before anything else and
/// derives what its pages are known by from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BoundProfile {
    pub(crate) id: i64,
    /// The first one this Mac bound, whose pages carry no profile in their keys.
    pub(crate) first: Option<i64>,
}

/// What the windows' panels were in a profile that is not bound.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct ParkedPanels {
    /// What its pages' keys carry.
    pub(crate) scope: Option<i64>,
    /// Where its panels are.
    pub(crate) places: Vec<(WindowPanelId, Destination)>,
    /// The registrations its web panels' pages were made from.
    pub(crate) addons: Vec<CarriedAddon>,
}

/// A web panel's registration, whole: the manifest leaves out what only a profile knows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct CarriedAddon {
    manifest: PanelAddonManifest,
    profile_origins: Option<std::collections::BTreeSet<String>>,
    orbit_route: Option<(u64, u64)>,
    settings: Option<serde_json::Map<String, serde_json::Value>>,
    order: Option<i64>,
    root_dir: Option<PathBuf>,
    entry_rel_path: Option<String>,
    synced: bool,
    bundled: bool,
}

impl CarriedAddon {
    /// `None` for a registration that holds a place without a page.
    pub(crate) fn of(addon: &PanelAddon) -> Option<Self> {
        let PanelAddon {
            manifest,
            root_dir,
            entry_rel_path,
            synced,
            bundled,
            placeholder,
        } = addon.clone();
        placeholder.is_none().then(|| Self {
            profile_origins: manifest.profile_origins.clone(),
            orbit_route: manifest
                .orbit_route
                .map(|route| (route.project_id, route.instance_id)),
            settings: manifest.settings.clone(),
            order: manifest.order,
            manifest,
            root_dir,
            entry_rel_path,
            synced,
            bundled,
        })
    }

    pub(crate) fn into_addon(self) -> PanelAddon {
        PanelAddon {
            manifest: PanelAddonManifest {
                profile_origins: self.profile_origins,
                orbit_route: self
                    .orbit_route
                    .map(|(project_id, instance_id)| OrbitRoute {
                        project_id,
                        instance_id,
                    }),
                settings: self.settings,
                order: self.order,
                ..self.manifest
            },
            root_dir: self.root_dir,
            entry_rel_path: self.entry_rel_path,
            synced: self.synced,
            bundled: self.bundled,
            placeholder: None,
        }
    }
}

/// The outgoing app's panel groups and their windows. An outgoing app from before them sends none,
/// which means none were open.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct GroupWindows {
    /// Every group, the last used first.
    pub(crate) groups: WindowGroups,
    /// The windows that are open, in the groups' order.
    pub(crate) windows: Vec<GroupWindow>,
    /// The profiles that are put away, each with what brings its panels back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) parked: Vec<ParkedPanels>,
    /// The group whose window has the keyboard. `None`: the main window, or no window of the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) key: Option<WindowGroupId>,
}

/// The outgoing app's last word: what changed since the new copy read the saved state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Go {
    /// Whether the outgoing app was the active app, so the new copy activates.
    pub(crate) active: bool,
    pub(crate) frame: Option<Frame>,
    pub(crate) selected_thread_id: Option<String>,
    /// The environment of the selected thread, as reading positions name it; an outgoing app
    /// older than this field leaves it out.
    #[serde(default)]
    pub(crate) selected_environment: Option<String>,
    pub(crate) reading_positions: Vec<SavedReadingPosition>,
    pub(crate) sidebar_scroll_y: Option<f32>,
    pub(crate) composer_selection: Option<SavedSelection>,
    pub(crate) focused_surface: Option<FocusedSurface>,
    /// The handover's nonce (the queue's replay ids name it).
    pub(crate) handover_nonce: u64,
    /// The final pages and focus, as sealed.
    pub(crate) pages: Vec<cutover::HandoverPageBinding>,
    /// The preview tabs the outgoing app detached, each with its exact server record; an
    /// outgoing app older than this field leaves it out.
    #[serde(default)]
    pub(crate) preview_tabs: Vec<conn_panel_browser::preview_host::HandoverPreviewTab>,
    /// The outgoing app's complete session state as it wrote it last, which the new copy
    /// applies authoritatively (sidebar, project, thread, panel layout): a pre-warmed copy read
    /// the saved state minutes earlier. An outgoing app older than this field leaves it out,
    /// and the new copy reads the file instead.
    #[serde(default)]
    pub(crate) session: Option<SessionState>,
    /// The new-thread draft on screen, when no thread is: the new copy switches to it.
    #[serde(default)]
    pub(crate) open_draft_id: Option<String>,
    /// The panel windows as they are at GO.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) group_windows: Option<GroupWindows>,
    /// The bound profile at GO; `None` without one, or from an outgoing app from before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) profile: Option<BoundProfile>,
}

impl Go {
    /// The group whose window had the keyboard, when it was not the main window.
    pub(crate) fn key_group(&self) -> Option<&WindowGroupId> {
        self.group_windows.as_ref()?.key.as_ref()
    }

    /// GO's pages, in order.
    pub(crate) fn page_ids(&self) -> Vec<u64> {
        self.pages.iter().map(|binding| binding.page).collect()
    }
}

/// What the outgoing app passes the new copy on its command line.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Launch {
    pub(crate) pid: u32,
    pub(crate) nonce: String,
    pub(crate) below: i64,
    pub(crate) frame: Frame,
    /// A background pre-warm ([`PREWARM_FLAG`]) rather than a launch for a click.
    pub(crate) prewarm: bool,
}

/// This process is the new copy of a handover.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Incoming {
    /// The outgoing app's process id.
    pub(crate) from: u32,
    /// The outgoing window's number.
    pub(crate) below: i64,
    /// The outgoing window's frame.
    pub(crate) frame: Frame,
    /// The channel folder.
    pub(crate) dir: PathBuf,
    /// Launched as a background pre-warm: an accessory app until GO promotes it.
    pub(crate) prewarm: bool,
}

impl Incoming {
    /// Reads the handover flags in `args`: `None` without any, an error when one is malformed,
    /// missing or repeated.
    pub(crate) fn parse(args: &[String], temp_dir: &Path) -> Result<Option<Self>, String> {
        let mut from = None;
        let mut nonce = None;
        let mut below = None;
        let mut frame = None;
        let mut prewarm = false;
        let mut seen = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let Some(rest) = arg.strip_prefix(FLAG_PREFIX) else {
                continue;
            };
            seen = true;
            if arg == PREWARM_FLAG {
                if std::mem::replace(&mut prewarm, true) {
                    return Err(format!("{PREWARM_FLAG} is repeated"));
                }
                continue;
            }
            let (name, value) = match rest.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (rest, args.next().cloned()),
            };
            let value = value.ok_or_else(|| format!("{FLAG_PREFIX}{name} has no value"))?;
            let slot = match name {
                "from" => &mut from,
                "nonce" => &mut nonce,
                "below" => &mut below,
                "frame" => &mut frame,
                "prewarm" => return Err(format!("{PREWARM_FLAG} takes no value")),
                _ => return Err(format!("unknown flag {FLAG_PREFIX}{name}")),
            };
            if slot.replace(value).is_some() {
                return Err(format!("{FLAG_PREFIX}{name} is repeated"));
            }
        }
        if !seen {
            return Ok(None);
        }
        let from = from
            .and_then(|raw| raw.parse::<u32>().ok())
            .filter(|pid| *pid > 0)
            .ok_or("invalid --handover-from")?;
        let nonce = nonce
            .filter(|nonce| valid_nonce(nonce))
            .ok_or("invalid --handover-nonce")?;
        let below = below
            .and_then(|raw| raw.parse::<i64>().ok())
            .filter(|number| *number > 0)
            .ok_or("invalid --handover-below")?;
        let frame = frame
            .as_deref()
            .and_then(Frame::parse)
            .ok_or("invalid --handover-frame")?;
        Ok(Some(Self {
            from,
            below,
            frame,
            dir: channel_dir(temp_dir, from, &nonce),
            prewarm,
        }))
    }
}

/// The new copy's command line: `prior` without any earlier handover flags or the one that made
/// this process wait for the state, then this launch's.
pub(crate) fn arguments(prior: impl IntoIterator<Item = String>, launch: &Launch) -> Vec<String> {
    let mut args = Vec::new();
    let mut prior = prior.into_iter();
    while let Some(arg) = prior.next() {
        if arg == crate::state_owner::WAIT_FLAG {
            continue;
        }
        if arg.starts_with(FLAG_PREFIX) {
            if arg != PREWARM_FLAG && !arg.contains('=') {
                prior.next();
            }
            continue;
        }
        args.push(arg);
    }
    args.extend([
        FROM_FLAG.to_owned(),
        launch.pid.to_string(),
        NONCE_FLAG.to_owned(),
        launch.nonce.clone(),
        BELOW_FLAG.to_owned(),
        launch.below.to_string(),
        FRAME_FLAG.to_owned(),
        launch.frame.to_arg(),
    ]);
    if launch.prewarm {
        args.push(PREWARM_FLAG.to_owned());
    }
    args
}

/// Non-empty ASCII hex, at most 64 characters, so it is safe in a folder name.
fn valid_nonce(nonce: &str) -> bool {
    (1..=64).contains(&nonce.len()) && nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// 16 random hex characters from the system's random source.
pub(crate) fn new_nonce() -> Option<String> {
    use std::io::Read as _;
    let mut bytes = [0_u8; 8];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .ok()?;
    Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The channel folder of the handover from `pid`.
pub(crate) fn channel_dir(temp_dir: &Path, pid: u32, nonce: &str) -> PathBuf {
    temp_dir.join(format!("conn-handover-{pid}-{nonce}"))
}

/// Creates the channel folder, `0700`. Fails when it exists.
pub(crate) fn create_channel(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new().mode(0o700).create(dir)?;
    verify_channel(dir)
}

/// The channel folder is a real folder of this user's that no one else can enter.
pub(crate) fn verify_channel(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(refused("the handover folder is not a folder"));
    }
    if Some(meta.uid()) != current_uid() {
        return Err(refused("the handover folder belongs to another user"));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(refused("the handover folder is open to other users"));
    }
    Ok(())
}

fn refused(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, why)
}

/// Writes `bytes` as `name` in the channel folder, whole: a `0600` temporary file, then a rename.
pub(crate) fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    verify_channel(dir)?;
    if name.contains('/') || name.starts_with('.') {
        return Err(refused("invalid handover file name"));
    }
    let tmp = dir.join(format!(".{name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    drop(file);
    std::fs::rename(&tmp, dir.join(name))
}

/// Reads `name` from the channel folder: only a regular file of this user's.
pub(crate) fn read_file(dir: &Path, name: &str) -> Option<Vec<u8>> {
    use std::os::unix::fs::MetadataExt as _;
    verify_channel(dir).ok()?;
    let path = dir.join(name);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || Some(meta.uid()) != current_uid() {
        return None;
    }
    std::fs::read(path).ok()
}

pub(crate) fn write_message<T: Serialize>(dir: &Path, name: &str, message: &T) -> io::Result<()> {
    let json = serde_json::to_vec(message).map_err(io::Error::other)?;
    write_file(dir, name, &json)
}

pub(crate) fn read_message<T: DeserializeOwned>(dir: &Path, name: &str) -> Option<T> {
    serde_json::from_slice(&read_file(dir, name)?).ok()
}

/// Opens the lock file `name` in the channel folder (`0600`, never through a symlink).
pub(crate) fn lock_file(dir: &Path, name: &str) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    verify_channel(dir)?;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(name))
}

/// Takes the lock `name`, waiting for it; held until the returned file is dropped or the process
/// exits.
pub(crate) fn hold_lock(dir: &Path, name: &str) -> io::Result<std::fs::File> {
    let file = lock_file(dir, name)?;
    file.lock()?;
    Ok(file)
}

/// Takes the lock `name` if no process holds it.
pub(crate) fn try_hold_lock(dir: &Path, name: &str) -> io::Result<Option<std::fs::File>> {
    let file = lock_file(dir, name)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

/// Whether no process holds the lock `name`: it was taken here, or the channel (or the lock
/// file) is gone. Any other error (`EMFILE`, `EACCES`, …) counts as held, never as an exit.
pub(crate) fn lock_free(dir: &Path, name: &str) -> bool {
    match try_hold_lock(dir, name) {
        Ok(held) => held.is_some(),
        Err(err) => err.kind() == io::ErrorKind::NotFound,
    }
}

/// Whether the new copy `started` committed.
pub(crate) fn committed(dir: &Path, started: Started) -> bool {
    read_message::<Pid>(dir, DONE).is_some_and(|done| done.pid == started.pid)
}

/// Whether a window in this state can hand over: shown, not in the Dock, not full screen (its
/// own Space), and the app not hidden.
pub(crate) fn can_hand_over(
    visible: bool,
    miniaturized: bool,
    fullscreen: bool,
    app_hidden: bool,
) -> bool {
    visible && !miniaturized && !fullscreen && !app_hidden
}

/// Whether the new copy is ready to show: its restored view has settled and the restored thread
/// is not still reading history, or it has waited [`LOAD_TIMEOUT`].
pub(crate) fn is_ready(elapsed: Duration, settled: bool, history_busy: bool) -> bool {
    elapsed >= LOAD_TIMEOUT || settled && !history_busy
}

/// Launches the bundle at `bundle` as a new instance without activating it, with `args`.
pub(crate) fn launch(bundle: &Path, args: &[String]) -> io::Result<()> {
    if !cfg!(target_os = "macos") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a handover needs macOS",
        ));
    }
    let status = std::process::Command::new("/usr/bin/open")
        .arg("-n")
        .arg("-g")
        .arg(bundle)
        .arg("--args")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("open exited with {status}")))
    }
}

// ---- Process state ----------------------------------------------------------------------

/// The handover's process-wide flags. Tests keep their own per thread ([`TestHandover`]).
struct Flags {
    /// The new copy committed (or the old process went away first): it may write state.
    taken_over: AtomicBool,
    /// The outgoing app wrote its last state and handed over; it writes nothing more.
    handed_over: AtomicBool,
    /// The old process exited: the new copy may start what one process at a time may hold.
    outgoing_gone: AtomicBool,
    /// A pre-warmed new copy became a regular app (Dock icon, may be active).
    promoted: AtomicBool,
}

impl Flags {
    const fn new() -> Self {
        Self {
            taken_over: AtomicBool::new(false),
            handed_over: AtomicBool::new(false),
            outgoing_gone: AtomicBool::new(false),
            promoted: AtomicBool::new(false),
        }
    }
}

#[cfg(not(test))]
static FLAGS: Flags = Flags::new();
static INCOMING: OnceLock<Option<Incoming>> = OnceLock::new();
/// The new copy's [`INCOMING_LOCK`], held for the life of the process.
static INCOMING_HELD: OnceLock<std::fs::File> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_FLAGS: &'static Flags = Box::leak(Box::new(Flags::new()));
    static TEST_INCOMING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TEST_PREWARM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TEST_PANEL_SUBSCRIPTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts an agent panel subscription this thread made (tests).
#[cfg(test)]
pub(crate) fn note_panel_subscription() {
    TEST_PANEL_SUBSCRIPTIONS.with(|count| count.set(count.get() + 1));
}

/// Agent panel subscriptions this thread made since its [`TestHandover`] began.
#[cfg(test)]
pub(crate) fn panel_subscriptions() -> usize {
    TEST_PANEL_SUBSCRIPTIONS.with(std::cell::Cell::get)
}

fn flags() -> &'static Flags {
    #[cfg(test)]
    {
        TEST_FLAGS.with(|flags| *flags)
    }
    #[cfg(not(test))]
    {
        &FLAGS
    }
}

/// Whether this process is the new copy of a handover, also once it took over.
pub(crate) fn is_incoming() -> bool {
    #[cfg(test)]
    {
        TEST_INCOMING.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        incoming().is_some()
    }
}

/// Whether this process was launched as a background pre-warm ([`PREWARM_FLAG`]).
pub(crate) fn is_prewarm() -> bool {
    #[cfg(test)]
    {
        TEST_PREWARM.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        incoming().is_some_and(|incoming| incoming.prewarm)
    }
}

/// Reads this launch's handover flags and, for a handover, takes [`INCOMING_LOCK`] and tells the
/// outgoing app it started. A launch whose handover cannot go on exits: its outgoing app gave up
/// on it (or cancelled), and stays.
pub(crate) fn announce_start() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let incoming = match Incoming::parse(&args, &std::env::temp_dir()) {
        Ok(None) => None,
        Ok(Some(incoming)) => {
            let pid = std::process::id();
            let started = Started {
                pid,
                start_time: process_start_time(pid).unwrap_or(0),
            };
            let announced = match try_hold_lock(&incoming.dir, INCOMING_LOCK) {
                Ok(Some(lock)) if !cutover::outcome_exists(&incoming.dir) => {
                    let _ = INCOMING_HELD.set(lock);
                    write_message(&incoming.dir, STARTED, &started)
                }
                Ok(_) => Err(io::Error::other("the handover was cancelled or taken")),
                Err(err) => Err(err),
            };
            if let Err(err) = announced {
                log::warn!("handover: could not answer the outgoing app ({err}); exiting");
                std::process::exit(0);
            }
            Some(incoming)
        }
        Err(why) => {
            log::warn!("handover: {why}; exiting");
            std::process::exit(0);
        }
    };
    let _ = INCOMING.set(incoming);
}

#[cfg(test)]
thread_local! {
    /// The handover this thread's app is the new copy of.
    pub(crate) static TEST_INCOMING_AT: std::cell::Cell<Option<&'static Incoming>> =
        const { std::cell::Cell::new(None) };
    /// Blocking work gets a thread of its own, as in the app: its test's app goes on meanwhile.
    pub(crate) static TEST_THREADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether the new copy, which has this process's id in a test, has exited.
    pub(crate) static TEST_GUEST_EXITED: std::cell::RefCell<Option<std::sync::Arc<AtomicBool>>> =
        const { std::cell::RefCell::new(None) };
}

/// The parts of a handover that block their thread: they wait for the other copy or the host.
pub(crate) trait Blocking {
    /// Runs `work` off the main thread.
    fn run_blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> gpui_kit::Task<T>;
}

impl Blocking for gpui_kit::BackgroundExecutor {
    fn run_blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> gpui_kit::Task<T> {
        #[cfg(test)]
        if TEST_THREADS.get() {
            let queue = conn_panel_browser::handover_queue::share_for_test();
            let views = conn_panel_browser::handover_observer::share_for_test();
            let exited = TEST_GUEST_EXITED.with_borrow(Clone::clone);
            let (done, result) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                queue();
                views();
                TEST_GUEST_EXITED.set(exited);
                let _ = done.send(work());
            });
            let executor = self.clone();
            return self.spawn(async move {
                loop {
                    if let Ok(result) = result.try_recv() {
                        return result;
                    }
                    executor.timer(Duration::from_millis(5)).await;
                }
            });
        }
        self.spawn(async move { work() })
    }
}

/// This process's handover from an outgoing app, if it is the new copy of one.
pub(crate) fn incoming() -> Option<&'static Incoming> {
    #[cfg(test)]
    if let Some(incoming) = TEST_INCOMING_AT.get() {
        return Some(incoming);
    }
    INCOMING.get().and_then(Option::as_ref)
}

/// The new copy has not committed yet: it is a quiet guest that writes no state.
pub(crate) fn waiting() -> bool {
    is_incoming() && !flags().taken_over.load(Ordering::Acquire)
}

/// The outgoing app handed over and writes nothing more.
pub(crate) fn handed_over() -> bool {
    flags().handed_over.load(Ordering::Acquire)
}

/// This is the new copy and the old process still runs: the control socket, the outbox, agent
/// panels, preview hosting and Chromium wait for it to exit.
pub(crate) fn outgoing_alive() -> bool {
    is_incoming() && !flags().outgoing_gone.load(Ordering::Acquire)
}

/// A pre-warmed new copy that has not taken over: an accessory app that never activates, never
/// raises its window and defers deep links.
pub(crate) fn prewarmed() -> bool {
    is_prewarm() && waiting()
}

/// Whether this process alone owns the app: it is no guest, or a guest that took over once the
/// old process exited, and it has not handed over. Only such a process launches (or pre-warms)
/// a new copy, so a guest never starts a nested one.
pub(crate) fn exclusive() -> bool {
    !waiting() && !outgoing_alive() && !handed_over()
}

/// Marks a pre-warmed new copy promoted to a regular app. Returns whether it was not yet.
pub(crate) fn mark_promoted() -> bool {
    !flags().promoted.swap(true, Ordering::AcqRel)
}

/// Whether a pre-warmed new copy was promoted to a regular app.
#[cfg(test)]
pub(crate) fn promoted() -> bool {
    flags().promoted.load(Ordering::Acquire)
}

/// The outgoing app hands activation to the new copy `incoming` only when GO says it was the
/// active app and it still is now (`live_active`, read right before GO): behind another app
/// (or on another Space) nothing is activated and the windows only swap in place. Returns
/// whether `activate` was asked.
pub(crate) fn hand_activation_to(
    incoming: u32,
    go_active: bool,
    live_active: bool,
    activate: &mut dyn FnMut(u32) -> bool,
) -> Option<bool> {
    (go_active && live_active).then(|| activate(incoming))
}

/// The two processes of a handover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HandoverPair {
    pub(crate) outgoing: u32,
    pub(crate) incoming: u32,
}

/// The two processes of the handover this process is the new copy of.
pub(crate) fn incoming_pair() -> Option<HandoverPair> {
    let incoming_pid = std::process::id();
    #[cfg(test)]
    {
        is_incoming().then_some(HandoverPair {
            outgoing: 1,
            incoming: incoming_pid,
        })
    }
    #[cfg(not(test))]
    {
        incoming().map(|incoming| HandoverPair {
            outgoing: incoming.from,
            incoming: incoming_pid,
        })
    }
}

/// Foreground and Space, read live from the system right before an activation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Foreground {
    /// The frontmost app's process id, when it could be read.
    pub(crate) frontmost_pid: Option<u32>,
    /// Whether this process's window is on the active Space, when it could be read.
    pub(crate) on_active_space: Option<bool>,
}

/// The one rule both sides of a handover apply before every `activate` (the outgoing app's
/// `activate_app` of the new copy, its final retry after the cutover, and the new copy's own
/// activation and its retries): GO said the outgoing app was active, and right now the frontmost
/// app is still one of the two handover processes and this window is on the active Space. A user
/// who switched apps or Spaces after GO keeps what they switched to; unknown state never
/// activates.
pub(crate) fn may_activate(go_active: bool, pair: HandoverPair, now: Foreground) -> bool {
    go_active
        && now
            .frontmost_pid
            .is_some_and(|pid| pid == pair.outgoing || pid == pair.incoming)
        && now.on_active_space == Some(true)
}

/// What the new copy's activation wait does next, after GO revealed its window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivationStep {
    /// This copy is the active app, the wait is over, or the cutover ended it.
    Done,
    /// The user switched apps or Spaces since GO (or it cannot be read): no more activation.
    Cancel,
    /// Ask for activation once more.
    Retry,
    /// Wait for the system to activate this copy.
    Wait,
}

/// One turn of the new copy's activation wait.
pub(crate) fn activation_step(
    go_active: bool,
    app_active: bool,
    waited: Duration,
    retried: bool,
    finished: bool,
    pair: HandoverPair,
    now: Foreground,
) -> ActivationStep {
    if !go_active || app_active || waited >= ACTIVATION_WAIT || finished {
        return ActivationStep::Done;
    }
    if !may_activate(go_active, pair, now) {
        return ActivationStep::Cancel;
    }
    if !retried && waited >= ACTIVATION_WAIT / 2 {
        ActivationStep::Retry
    } else {
        ActivationStep::Wait
    }
}

/// Whether the outgoing app asks once more for the new copy's activation after the cutover: GO
/// said active, this app is still the active one, and [`may_activate`] holds right now.
pub(crate) fn final_activation(
    go_active: bool,
    live_active: bool,
    pair: HandoverPair,
    now: Foreground,
) -> bool {
    live_active && may_activate(go_active, pair, now)
}

/// Reads [`Foreground`] now for `window` (on macOS: `NSWorkspace.frontmostApplication` and
/// `-[NSWindow isOnActiveSpace]`). Unknown elsewhere.
pub(crate) fn foreground(window: &gpui_kit::Window) -> Foreground {
    #[cfg(test)]
    if let Some(now) = TEST_FOREGROUND.with(std::cell::Cell::get) {
        return now;
    }
    #[cfg(target_os = "macos")]
    {
        Foreground {
            frontmost_pid: mac::frontmost_pid(),
            on_active_space: mac::on_active_space(window),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = window;
        Foreground::default()
    }
}

/// Live AppKit busy probes for idle auto-reload; `None` where they cannot be read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NativeBusy {
    /// A mouse button is down (`+[NSEvent pressedMouseButtons]`).
    pub(crate) pointer_down: Option<bool>,
    /// The key window's first responder has marked text (an IME composition).
    pub(crate) ime_composing: Option<bool>,
    /// A modal window runs or a sheet is attached to one of this app's windows.
    pub(crate) modal_open: Option<bool>,
    /// An open or save panel of this app is visible.
    pub(crate) file_picker_open: Option<bool>,
}

/// Reads [`NativeBusy`] now.
pub(crate) fn native_busy() -> NativeBusy {
    #[cfg(test)]
    if let Some(busy) = TEST_NATIVE_BUSY.with(std::cell::Cell::get) {
        return busy;
    }
    #[cfg(target_os = "macos")]
    {
        mac::native_busy()
    }
    #[cfg(not(target_os = "macos"))]
    {
        NativeBusy::default()
    }
}

/// What a test's windows were told, since the test platform has no AppKit windows.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Placed {
    /// Invisible at a frame, under a window number.
    Concealed(Frame, i64),
    /// Shown under a window number.
    Under(i64),
    /// A normal window at a frame, active or not.
    TookOver(Option<Frame>, bool),
    /// Asked to be the active app's key window.
    Activated,
}

/// The windows of a test: where each one is for [`outgoing_spot`], and what each was told.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct TestWindows {
    /// `None`: in the Dock or full screen. A window not named here reads as the platform says.
    pub(crate) spots: std::collections::HashMap<gpui_kit::WindowId, Option<(i64, Frame)>>,
    pub(crate) placed: Vec<(gpui_kit::WindowId, Placed)>,
    /// Whether the app is the active one.
    pub(crate) active: bool,
    /// Whether the app's windows take clicks, once that was set.
    pub(crate) clicks: Option<bool>,
    /// Every window went off screen.
    pub(crate) hidden: bool,
}

#[cfg(test)]
fn note_placed(window: &gpui_kit::Window, placed: Placed) {
    let id = window.window_handle().window_id();
    TEST_WINDOWS.with_borrow_mut(|windows| windows.placed.push((id, placed)));
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_WINDOWS: std::cell::RefCell<TestWindows> =
        std::cell::RefCell::default();
    /// What [`foreground`] reads in this test, instead of the system.
    pub(crate) static TEST_FOREGROUND: std::cell::Cell<Option<Foreground>> =
        const { std::cell::Cell::new(None) };
    /// What [`native_busy`] reads in this test, instead of AppKit.
    pub(crate) static TEST_NATIVE_BUSY: std::cell::Cell<Option<NativeBusy>> =
        const { std::cell::Cell::new(None) };
}

/// Whether this process may write its state files (session, drafts, sidebar, panels, shells).
pub(crate) fn saves_allowed() -> bool {
    !waiting() && !handed_over()
}

pub(crate) fn mark_taken_over() {
    flags().taken_over.store(true, Ordering::Release);
}

pub(crate) fn mark_outgoing_gone() {
    flags().outgoing_gone.store(true, Ordering::Release);
}

pub(crate) fn set_handed_over(handed_over: bool) {
    flags().handed_over.store(handed_over, Ordering::Release);
}

#[cfg(test)]
pub(crate) use conn_panel_browser::agent_calls::AgentCallGuard;
pub(crate) use conn_panel_browser::agent_calls::{
    begin_drain as drain_agent_calls, in_flight as in_flight_agent_calls,
    reopen as admit_agent_calls, try_admit as try_admit_agent_call,
};

/// Gives a test a fresh handover state on its thread, and clears it again when dropped.
#[cfg(test)]
pub(crate) struct TestHandover(());

#[cfg(test)]
impl TestHandover {
    /// This thread plays the new copy, waiting to take over.
    pub(crate) fn incoming() -> Self {
        Self::reset();
        TEST_INCOMING.with(|incoming| incoming.set(true));
        Self(())
    }

    /// This thread plays a pre-warmed new copy, waiting for GO.
    pub(crate) fn prewarmed() -> Self {
        let state = Self::incoming();
        TEST_PREWARM.with(|prewarm| prewarm.set(true));
        state
    }

    /// This thread plays a normal app (or the outgoing one).
    pub(crate) fn outgoing() -> Self {
        Self::reset();
        Self(())
    }

    fn reset() {
        TEST_INCOMING.with(|incoming| incoming.set(false));
        TEST_PREWARM.with(|prewarm| prewarm.set(false));
        TEST_PANEL_SUBSCRIPTIONS.with(|count| count.set(0));
        let flags = flags();
        flags.taken_over.store(false, Ordering::Release);
        flags.handed_over.store(false, Ordering::Release);
        flags.outgoing_gone.store(false, Ordering::Release);
        flags.promoted.store(false, Ordering::Release);
        TEST_WINDOWS.take();
        TEST_INCOMING_AT.set(None);
        TEST_THREADS.set(false);
        TEST_GUEST_EXITED.take();
        conn_panel_browser::agent_calls::reset_for_test();
    }
}

#[cfg(test)]
impl Drop for TestHandover {
    fn drop(&mut self) {
        Self::reset();
    }
}

// ---- AppKit and processes -----------------------------------------------------------------

/// The outgoing window's number and frame, when it can hand over.
pub(crate) fn outgoing_spot(window: &gpui_kit::Window) -> Option<(i64, Frame)> {
    #[cfg(test)]
    {
        let id = window.window_handle().window_id();
        if let Some(spot) = TEST_WINDOWS.with_borrow(|windows| windows.spots.get(&id).copied()) {
            return spot;
        }
    }
    #[cfg(target_os = "macos")]
    {
        mac::outgoing_spot(window)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = window;
        None
    }
}

/// Makes the new window invisible and click-through at `frame`, under window `below`.
pub(crate) fn conceal(window: &gpui_kit::Window, frame: Frame, below: i64) {
    #[cfg(test)]
    note_placed(window, Placed::Concealed(frame, below));
    #[cfg(target_os = "macos")]
    mac::conceal(window, frame, below);
    #[cfg(not(target_os = "macos"))]
    let _ = (window, frame, below);
}

/// Shows the new window under window `below`, still click-through.
pub(crate) fn show_under(window: &gpui_kit::Window, below: i64) {
    #[cfg(test)]
    note_placed(window, Placed::Under(below));
    #[cfg(target_os = "macos")]
    mac::show_under(window, below);
    #[cfg(not(target_os = "macos"))]
    let _ = (window, below);
}

/// Shows the new window as a normal one, at `frame` when given, active when `activate`. It stays
/// click-through until [`take_clicks_again`].
pub(crate) fn take_over(window: &gpui_kit::Window, frame: Option<Frame>, activate: bool) {
    #[cfg(test)]
    note_placed(window, Placed::TookOver(frame, activate));
    #[cfg(target_os = "macos")]
    mac::take_over(window, frame, activate);
    #[cfg(not(target_os = "macos"))]
    let _ = (window, frame, activate);
}

/// Asks for this app to be active with `window` key and in front (`activateIgnoringOtherApps:`
/// and `makeKeyAndOrderFront:`).
pub(crate) fn activate(window: &gpui_kit::Window) {
    #[cfg(test)]
    note_placed(window, Placed::Activated);
    #[cfg(target_os = "macos")]
    mac::activate(window);
    #[cfg(not(target_os = "macos"))]
    let _ = window;
}

/// `isActive=… isKeyWindow=… isVisible=…` for the handover log.
pub(crate) fn window_state(window: &gpui_kit::Window) -> String {
    #[cfg(target_os = "macos")]
    let (key, visible) = mac::window_flags(window);
    #[cfg(not(target_os = "macos"))]
    let (key, visible) = (false, false);
    let _ = window;
    format!(
        "isActive={} isKeyWindow={key} isVisible={visible}",
        app_active()
    )
}

/// The outgoing app, still active, makes the new copy `pid` the active app.
pub(crate) fn activate_app(pid: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::activate_app(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        false
    }
}

/// The running apps with this `CFBundleIdentifier`, this process left out.
pub(crate) fn running_apps(bundle_id: &str) -> Vec<Started> {
    #[cfg(target_os = "macos")]
    let pids = mac::running_apps(bundle_id);
    #[cfg(not(target_os = "macos"))]
    let pids: Vec<u32> = {
        let _ = bundle_id;
        Vec::new()
    };
    pids.into_iter()
        .filter(|pid| *pid != std::process::id())
        .filter_map(identity_of)
        .collect()
}

/// The process `pid` as it runs now, told apart from a later one that reuses its id.
pub(crate) fn identity_of(pid: u32) -> Option<Started> {
    process_start_time(pid).map(|start_time| Started { pid, start_time })
}

/// The bundle the app `pid` was launched from.
pub(crate) fn bundle_path(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        mac::bundle_path(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// Whether this app is the active app.
pub(crate) fn app_active() -> bool {
    #[cfg(test)]
    if TEST_WINDOWS.with_borrow(|windows| windows.active) {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        mac::app_active()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Lets the app with process id `pid` activate next (macOS 14 and later).
pub(crate) fn yield_to(pid: u32) {
    #[cfg(target_os = "macos")]
    mac::yield_to(pid);
    #[cfg(not(target_os = "macos"))]
    let _ = pid;
}

/// Makes every window of this app click-through.
pub(crate) fn stop_taking_clicks() {
    #[cfg(test)]
    TEST_WINDOWS.with_borrow_mut(|windows| windows.clicks = Some(false));
    #[cfg(target_os = "macos")]
    mac::set_ignores_clicks(true);
}

/// Undoes [`stop_taking_clicks`].
pub(crate) fn take_clicks_again() {
    #[cfg(test)]
    TEST_WINDOWS.with_borrow_mut(|windows| windows.clicks = Some(true));
    #[cfg(target_os = "macos")]
    mac::set_ignores_clicks(false);
}

/// Takes every window of this app off screen at once, without animation.
pub(crate) fn hide_all() {
    #[cfg(test)]
    TEST_WINDOWS.with_borrow_mut(|windows| windows.hidden = true);
    #[cfg(target_os = "macos")]
    mac::hide_all();
}

/// When process `pid` started, in microseconds since the epoch.
pub(crate) fn process_start_time(pid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        mac::process_start_time(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// Whether the new copy `started` still runs: its process id names a process that started at
/// the same time (a process that reuses the id started at another). Unknown start times never
/// match.
pub(crate) fn process_matches(started: Started) -> bool {
    #[cfg(test)]
    if let Some(exited) = TEST_GUEST_EXITED.with_borrow(Clone::clone) {
        return !exited.load(Ordering::Acquire);
    }
    started.start_time != 0 && process_start_time(started.pid) == Some(started.start_time)
}

/// Ends the new copy `started` (`SIGTERM`, or `SIGKILL` when `kill`), only while
/// [`process_matches`], checked right before the signal.
pub(crate) fn terminate(started: Started, kill: bool) {
    if !process_matches(started) {
        return;
    }
    #[cfg(target_os = "macos")]
    mac::terminate(started.pid, kill);
    #[cfg(not(target_os = "macos"))]
    let _ = kill;
}

fn current_uid() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        Some(mac::uid())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::path::PathBuf;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    use super::Frame;

    /// `NSWindowStyleMaskFullScreen`.
    const FULL_SCREEN: usize = 1 << 14;
    /// `NSWindowBelow`.
    const ORDER_BELOW: isize = -1;
    /// `NSWindowAnimationBehaviorDefault`.
    const ANIMATION_DEFAULT: isize = 0;
    /// `NSWindowAnimationBehaviorNone`.
    const ANIMATION_NONE: isize = 2;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NsRect {
        origin: NsPoint,
        size: NsSize,
    }
    // SAFETY: `NsPoint` matches AppKit `NSPoint` (`CGPoint`: two f64s).
    unsafe impl objc2::Encode for NsPoint {
        const ENCODING: objc2::Encoding =
            objc2::Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }
    // SAFETY: `NsSize` matches AppKit `NSSize` (`CGSize`: two f64s).
    unsafe impl objc2::Encode for NsSize {
        const ENCODING: objc2::Encoding =
            objc2::Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }
    // SAFETY: `NsRect` matches AppKit `NSRect` (`CGRect`: `CGPoint` + `CGSize`).
    unsafe impl objc2::Encode for NsRect {
        const ENCODING: objc2::Encoding =
            objc2::Encoding::Struct("CGRect", &[NsPoint::ENCODING, NsSize::ENCODING]);
    }

    impl From<Frame> for NsRect {
        fn from(frame: Frame) -> Self {
            Self {
                origin: NsPoint {
                    x: frame.x,
                    y: frame.y,
                },
                size: NsSize {
                    width: frame.width,
                    height: frame.height,
                },
            }
        }
    }

    impl NsRect {
        fn frame(self) -> Option<Frame> {
            Frame::new(
                self.origin.x,
                self.origin.y,
                self.size.width,
                self.size.height,
            )
        }
    }

    /// The `NSWindow` of a GPUI window.
    fn ns_window(window: &gpui_kit::Window) -> Option<Retained<AnyObject>> {
        let handle = HasWindowHandle::window_handle(window).ok()?;
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return None;
        };
        // SAFETY: `handle.ns_view` is the window's live `NSView`, used on the main thread while
        // GPUI lends us the window; `-[NSView window]` returns its `NSWindow` or nil.
        unsafe {
            let view: &AnyObject = handle.ns_view.cast::<AnyObject>().as_ref();
            objc2::msg_send![view, window]
        }
    }

    /// `NSApp`.
    fn ns_app() -> Option<Retained<AnyObject>> {
        let class = AnyClass::get(c"NSApplication")?;
        // SAFETY: `+[NSApplication sharedApplication]` returns the app singleton; called on the
        // main thread, which GPUI runs AppKit on.
        unsafe { objc2::msg_send![class, sharedApplication] }
    }

    /// Every window of this app (`NSApp.windows`).
    fn app_windows() -> Vec<Retained<AnyObject>> {
        let Some(app) = ns_app() else {
            return Vec::new();
        };
        // SAFETY: `-[NSApplication windows]` returns an `NSArray` of `NSWindow`s; `count` and
        // `objectAtIndex:` with an index below `count` are valid on it, on the main thread.
        unsafe {
            let windows: Option<Retained<AnyObject>> = objc2::msg_send![&*app, windows];
            let Some(windows) = windows else {
                return Vec::new();
            };
            let count: usize = objc2::msg_send![&*windows, count];
            (0..count)
                .filter_map(|index| -> Option<Retained<AnyObject>> {
                    objc2::msg_send![&*windows, objectAtIndex: index]
                })
                .collect()
        }
    }

    pub(super) fn outgoing_spot(window: &gpui_kit::Window) -> Option<(i64, Frame)> {
        let ns_window = ns_window(window)?;
        let app = ns_app()?;
        // SAFETY: Documented `NSWindow`/`NSApplication` getters on live objects, on the main
        // thread: `isVisible`, `isMiniaturized`, `isHidden` return `BOOL`; `styleMask` returns
        // `NSWindowStyleMask` (`NSUInteger`); `windowNumber` returns `NSInteger`; `frame` returns
        // `NSRect`.
        let (visible, miniaturized, style, hidden, number, rect) = unsafe {
            let visible: bool = objc2::msg_send![&*ns_window, isVisible];
            let miniaturized: bool = objc2::msg_send![&*ns_window, isMiniaturized];
            let style: usize = objc2::msg_send![&*ns_window, styleMask];
            let hidden: bool = objc2::msg_send![&*app, isHidden];
            let number: isize = objc2::msg_send![&*ns_window, windowNumber];
            let rect: NsRect = objc2::msg_send![&*ns_window, frame];
            (visible, miniaturized, style, hidden, number, rect)
        };
        let fullscreen = style & FULL_SCREEN != 0;
        if !super::can_hand_over(visible, miniaturized, fullscreen, hidden) || number <= 0 {
            return None;
        }
        Some((i64::try_from(number).ok()?, rect.frame()?))
    }

    /// Orders `ns_window` under window number `below`, or to the back without one.
    fn order_below(ns_window: &AnyObject, below: i64) {
        match isize::try_from(below) {
            Ok(below) => {
                // SAFETY: `-[NSWindow orderWindow:relativeTo:]` takes an `NSWindowOrderingMode`
                // and a window number (both `NSInteger`); a number of no window orders it alone.
                unsafe {
                    let _: () =
                        objc2::msg_send![ns_window, orderWindow: ORDER_BELOW, relativeTo: below];
                }
            }
            Err(_) => {
                // SAFETY: `-[NSWindow orderBack:]` takes a nullable sender.
                unsafe {
                    let _: () =
                        objc2::msg_send![ns_window, orderBack: std::ptr::null_mut::<AnyObject>()];
                }
            }
        }
    }

    pub(super) fn conceal(window: &gpui_kit::Window, frame: Frame, below: i64) {
        let Some(ns_window) = ns_window(window) else {
            return;
        };
        // SAFETY: Documented `NSWindow` setters on a live window, on the main thread:
        // `setAlphaValue:` takes a `CGFloat`, `setIgnoresMouseEvents:` and `setHasShadow:` a
        // `BOOL`, `setAnimationBehavior:` an `NSWindowAnimationBehavior` (`NSInteger`),
        // `setFrame:display:` an `NSRect` and a `BOOL`.
        unsafe {
            let _: () = objc2::msg_send![&*ns_window, setAlphaValue: 0.0_f64];
            let _: () = objc2::msg_send![&*ns_window, setIgnoresMouseEvents: true];
            let _: () = objc2::msg_send![&*ns_window, setHasShadow: false];
            let _: () = objc2::msg_send![&*ns_window, setAnimationBehavior: ANIMATION_NONE];
            let _: () =
                objc2::msg_send![&*ns_window, setFrame: NsRect::from(frame), display: false];
        }
        order_below(&ns_window, below);
    }

    pub(super) fn show_under(window: &gpui_kit::Window, below: i64) {
        let Some(ns_window) = ns_window(window) else {
            return;
        };
        order_below(&ns_window, below);
        // SAFETY: `-[NSWindow setAlphaValue:]` takes a `CGFloat`, on a live window on the main
        // thread. The shadow and click-through stay until `take_over`.
        unsafe {
            let _: () = objc2::msg_send![&*ns_window, setAlphaValue: 1.0_f64];
        }
    }

    pub(super) fn take_over(window: &gpui_kit::Window, frame: Option<Frame>, activate: bool) {
        let Some(ns_window) = ns_window(window) else {
            return;
        };
        // SAFETY: Documented `NSWindow` getters and setters on a live window, on the main thread
        // (`frame` returns an `NSRect`; the setters take the types named in `conceal`;
        // `isVisible` returns a `BOOL`; `orderFront:` takes a nullable sender).
        unsafe {
            if let Some(frame) = frame {
                let current: NsRect = objc2::msg_send![&*ns_window, frame];
                if current.frame() != Some(frame) {
                    let _: () =
                        objc2::msg_send![&*ns_window, setFrame: NsRect::from(frame), display: true];
                }
            }
            let _: () = objc2::msg_send![&*ns_window, setAlphaValue: 1.0_f64];
            let _: () = objc2::msg_send![&*ns_window, setHasShadow: true];
            let _: () = objc2::msg_send![&*ns_window, setAnimationBehavior: ANIMATION_DEFAULT];
            let visible: bool = objc2::msg_send![&*ns_window, isVisible];
            if !visible {
                let _: () =
                    objc2::msg_send![&*ns_window, orderFront: std::ptr::null_mut::<AnyObject>()];
            }
        }
        if activate {
            activate_window(&ns_window);
        }
    }

    pub(super) fn activate(window: &gpui_kit::Window) {
        if let Some(ns_window) = ns_window(window) {
            activate_window(&ns_window);
        }
    }

    /// Activates this app, then makes `ns_window` key and front.
    fn activate_window(ns_window: &AnyObject) {
        if let Some(app) = ns_app() {
            // SAFETY: `activateIgnoringOtherApps:` takes a `BOOL`, as GPUI's own `activate`
            // sends, on the main thread.
            unsafe {
                let _: () = objc2::msg_send![&*app, activateIgnoringOtherApps: true];
            }
        }
        // SAFETY: `-[NSWindow makeKeyAndOrderFront:]` takes a nullable sender, on a live window
        // on the main thread.
        unsafe {
            let _: () = objc2::msg_send![
                ns_window,
                makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()
            ];
        }
    }

    /// The window's `isKeyWindow` and `isVisible`.
    pub(super) fn window_flags(window: &gpui_kit::Window) -> (bool, bool) {
        let Some(ns_window) = ns_window(window) else {
            return (false, false);
        };
        // SAFETY: `isKeyWindow` and `isVisible` return a `BOOL`, on a live window on the main
        // thread.
        unsafe {
            (
                objc2::msg_send![&*ns_window, isKeyWindow],
                objc2::msg_send![&*ns_window, isVisible],
            )
        }
    }

    /// `+[NSRunningApplication runningApplicationWithProcessIdentifier:]`.
    fn running_app(pid: u32) -> Option<Retained<AnyObject>> {
        let class = AnyClass::get(c"NSRunningApplication")?;
        let pid = i32::try_from(pid).ok()?;
        // SAFETY: takes a `pid_t` and returns the app or nil.
        unsafe { objc2::msg_send![class, runningApplicationWithProcessIdentifier: pid] }
    }

    pub(super) fn running_apps(bundle_id: &str) -> Vec<u32> {
        let Some(class) = AnyClass::get(c"NSRunningApplication") else {
            return Vec::new();
        };
        let bundle_id = objc2_foundation::NSString::from_str(bundle_id);
        // SAFETY: `+runningApplicationsWithBundleIdentifier:` takes an `NSString` and returns an
        // `NSArray` of `NSRunningApplication`, whose `count` is an `NSUInteger`, whose
        // `objectAtIndex:` is called below that count, and whose `processIdentifier` is a `pid_t`.
        unsafe {
            let apps: Option<Retained<AnyObject>> =
                objc2::msg_send![class, runningApplicationsWithBundleIdentifier: &*bundle_id];
            let Some(apps) = apps else {
                return Vec::new();
            };
            let count: usize = objc2::msg_send![&*apps, count];
            (0..count)
                .filter_map(|index| {
                    let app: Retained<AnyObject> = objc2::msg_send![&*apps, objectAtIndex: index];
                    let pid: i32 = objc2::msg_send![&*app, processIdentifier];
                    u32::try_from(pid).ok().filter(|pid| *pid > 0)
                })
                .collect()
        }
    }

    pub(super) fn bundle_path(pid: u32) -> Option<PathBuf> {
        let app = running_app(pid)?;
        // SAFETY: `-[NSRunningApplication bundleURL]` returns an `NSURL` or nil, whose `path` is an
        // `NSString` or nil.
        let path: Option<Retained<objc2_foundation::NSString>> = unsafe {
            let url: Option<Retained<AnyObject>> = objc2::msg_send![&*app, bundleURL];
            objc2::msg_send![&*url?, path]
        };
        Some(PathBuf::from(path?.to_string()))
    }

    pub(super) fn activate_app(pid: u32) -> bool {
        /// `NSApplicationActivateIgnoringOtherApps`, which has no effect since macOS 14.
        const IGNORING_OTHER_APPS: usize = 1 << 1;
        let (Some(target), Some(class)) =
            (running_app(pid), AnyClass::get(c"NSRunningApplication"))
        else {
            return false;
        };
        // SAFETY: `+currentApplication` returns this app. `activateFromApplication:options:`
        // (macOS 14) takes an `NSRunningApplication` and `NSApplicationActivationOptions`
        // (`NSUInteger`) and is sent only when the target responds to it, else
        // `activateWithOptions:` takes the options; both return a `BOOL`.
        unsafe {
            let from_app: bool = objc2::msg_send![
                &*target,
                respondsToSelector: objc2::sel!(activateFromApplication:options:)
            ];
            let current: Option<Retained<AnyObject>> = objc2::msg_send![class, currentApplication];
            match current {
                Some(current) if from_app => objc2::msg_send![
                    &*target,
                    activateFromApplication: &*current,
                    options: 0_usize
                ],
                _ => objc2::msg_send![&*target, activateWithOptions: IGNORING_OTHER_APPS],
            }
        }
    }

    pub(super) fn app_active() -> bool {
        let Some(app) = ns_app() else {
            return false;
        };
        // SAFETY: `-[NSApplication isActive]` returns a `BOOL`, on the main thread.
        unsafe { objc2::msg_send![&*app, isActive] }
    }

    pub(super) fn yield_to(pid: u32) {
        let (Some(app), Some(target)) = (ns_app(), running_app(pid)) else {
            return;
        };
        // SAFETY: `yieldActivationToApplication:` (macOS 14) takes an `NSRunningApplication` and
        // is sent only when `NSApp` responds to it.
        unsafe {
            let can_yield: bool = objc2::msg_send![
                &*app,
                respondsToSelector: objc2::sel!(yieldActivationToApplication:)
            ];
            if can_yield {
                let _: () = objc2::msg_send![&*app, yieldActivationToApplication: &*target];
            }
        }
    }

    pub(super) fn set_ignores_clicks(ignores: bool) {
        for ns_window in app_windows() {
            // SAFETY: `-[NSWindow setIgnoresMouseEvents:]` takes a `BOOL`, on a live window on
            // the main thread.
            unsafe {
                let _: () = objc2::msg_send![&*ns_window, setIgnoresMouseEvents: ignores];
            }
        }
    }

    pub(super) fn hide_all() {
        for ns_window in app_windows() {
            // SAFETY: `isVisible` returns a `BOOL`; `setAnimationBehavior:` takes an
            // `NSInteger`; `orderOut:` takes a nullable sender; on live windows on the main
            // thread.
            unsafe {
                let visible: bool = objc2::msg_send![&*ns_window, isVisible];
                if visible {
                    let _: () = objc2::msg_send![&*ns_window, setAnimationBehavior: ANIMATION_NONE];
                    let _: () =
                        objc2::msg_send![&*ns_window, orderOut: std::ptr::null_mut::<AnyObject>()];
                }
            }
        }
    }

    pub(super) fn process_start_time(pid: u32) -> Option<u64> {
        let pid = libc::c_int::try_from(pid).ok().filter(|pid| *pid > 0)?;
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
        // SAFETY: `proc_pidinfo` writes at most `size` bytes into `info`, a buffer of that size.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if written != size {
            return None;
        }
        // SAFETY: `proc_pidinfo` filled the whole struct (checked above).
        let info = unsafe { info.assume_init() };
        Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }

    pub(super) fn terminate(pid: u32, kill: bool) {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return;
        };
        if pid <= 0 || pid == libc::pid_t::try_from(std::process::id()).unwrap_or(0) {
            return;
        }
        let signal = if kill { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: `kill` sends one signal to one process (`pid` is positive, never this one).
        unsafe {
            libc::kill(pid, signal);
        }
    }

    /// `NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier`.
    pub(super) fn frontmost_pid() -> Option<u32> {
        let class = AnyClass::get(c"NSWorkspace")?;
        // SAFETY: `+[NSWorkspace sharedWorkspace]` returns the shared workspace;
        // `frontmostApplication` returns an `NSRunningApplication` or nil, whose
        // `processIdentifier` returns a `pid_t`.
        let pid: i32 = unsafe {
            let workspace: Option<Retained<AnyObject>> = objc2::msg_send![class, sharedWorkspace];
            let app: Option<Retained<AnyObject>> =
                objc2::msg_send![&*workspace?, frontmostApplication];
            objc2::msg_send![&*app?, processIdentifier]
        };
        u32::try_from(pid).ok().filter(|pid| *pid > 0)
    }

    /// `-[NSWindow isOnActiveSpace]` of the GPUI window.
    pub(super) fn on_active_space(window: &gpui_kit::Window) -> Option<bool> {
        let ns_window = ns_window(window)?;
        // SAFETY: `isOnActiveSpace` returns a `BOOL`, on a live window on the main thread.
        Some(unsafe { objc2::msg_send![&*ns_window, isOnActiveSpace] })
    }

    pub(super) fn native_busy() -> super::NativeBusy {
        super::NativeBusy {
            pointer_down: pointer_down(),
            ime_composing: ime_composing(),
            modal_open: modal_open(),
            file_picker_open: file_picker_open(),
        }
    }

    fn pointer_down() -> Option<bool> {
        let class = AnyClass::get(c"NSEvent")?;
        // SAFETY: `+[NSEvent pressedMouseButtons]` returns an `NSUInteger` bit mask.
        let buttons: usize = unsafe { objc2::msg_send![class, pressedMouseButtons] };
        Some(buttons != 0)
    }

    fn ime_composing() -> Option<bool> {
        let app = ns_app()?;
        // SAFETY: `keyWindow` returns an `NSWindow` or nil and `firstResponder` an
        // `NSResponder` or nil, on the main thread. `hasMarkedText` (`NSTextInputClient`)
        // returns a `BOOL` and is sent only when the responder responds to it.
        unsafe {
            let key: Option<Retained<AnyObject>> = objc2::msg_send![&*app, keyWindow];
            let Some(key) = key else {
                // No key window: nothing composes in this app.
                return Some(false);
            };
            let responder: Option<Retained<AnyObject>> = objc2::msg_send![&*key, firstResponder];
            let Some(responder) = responder else {
                return Some(false);
            };
            let answers: bool =
                objc2::msg_send![&*responder, respondsToSelector: objc2::sel!(hasMarkedText)];
            if !answers {
                return Some(false);
            }
            Some(objc2::msg_send![&*responder, hasMarkedText])
        }
    }

    fn modal_open() -> Option<bool> {
        let app = ns_app()?;
        // SAFETY: `-[NSApplication modalWindow]` returns an `NSWindow` or nil, and
        // `-[NSWindow attachedSheet]` returns an `NSWindow` or nil, on the main thread.
        unsafe {
            let modal: Option<Retained<AnyObject>> = objc2::msg_send![&*app, modalWindow];
            if modal.is_some() {
                return Some(true);
            }
            for ns_window in app_windows() {
                let sheet: Option<Retained<AnyObject>> =
                    objc2::msg_send![&*ns_window, attachedSheet];
                if sheet.is_some() {
                    return Some(true);
                }
            }
        }
        Some(false)
    }

    fn file_picker_open() -> Option<bool> {
        let panel = AnyClass::get(c"NSSavePanel")?;
        for ns_window in app_windows() {
            // SAFETY: `isKindOfClass:` takes a class and `isVisible` returns a `BOOL`, on a live
            // window on the main thread. `NSOpenPanel` is a kind of `NSSavePanel`.
            let open: bool = unsafe {
                let kind: bool = objc2::msg_send![&*ns_window, isKindOfClass: panel];
                kind && objc2::msg_send![&*ns_window, isVisible]
            };
            if open {
                return Some(true);
            }
        }
        Some(false)
    }

    pub(super) fn uid() -> u32 {
        // SAFETY: `getuid` always succeeds and returns the process's real user id.
        unsafe { libc::getuid() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch() -> Launch {
        Launch {
            pid: 4242,
            nonce: "0123456789abcdef".to_owned(),
            below: 77,
            frame: Frame {
                x: -12.5,
                y: 40.0,
                width: 1440.0,
                height: 900.25,
            },
            prewarm: false,
        }
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn a_copy_that_cannot_ask_the_browser_host_leaves_live_pages_behind() {
        let said = |observer, other_build| Ready {
            observer: Some(observer),
            observer_other_build: Some(other_build),
            ..Ready::default()
        };
        let unavailable = said(ObserverReport::Unavailable, false);
        assert_eq!(unavailable.leaves_behind(1), Some(LeftBehind::NotConnected));
        assert_eq!(unavailable.leaves_behind(0), None, "nothing to leave");
        let other = said(ObserverReport::Unavailable, true);
        assert_eq!(other.leaves_behind(2), Some(LeftBehind::OtherBrowser));
        assert_eq!(said(ObserverReport::Painted, false).leaves_behind(2), None);
        // Connected, and the page has not painted yet or closed: the commit decides that.
        assert_eq!(said(ObserverReport::NoFrame, false).leaves_behind(2), None);
        // A copy too old to say it: the commit refuses what it cannot promote.
        assert_eq!(Ready::default().leaves_behind(2), None);
    }

    #[test]
    fn arguments_drop_earlier_handover_flags_and_append_this_launch() {
        let prior = strings(&[
            "--keep",
            "--wait-for-state",
            "--handover-from",
            "1",
            "--handover-nonce=aa",
            "conn://open?thread=t",
            "--handover-frame",
            "0,0,1,1",
        ]);
        let args = arguments(prior, &launch());
        assert_eq!(
            args,
            strings(&[
                "--keep",
                "conn://open?thread=t",
                "--handover-from",
                "4242",
                "--handover-nonce",
                "0123456789abcdef",
                "--handover-below",
                "77",
                "--handover-frame",
                "-12.5,40,1440,900.25",
            ])
        );
        let temp = Path::new("/tmp/t");
        let parsed = Incoming::parse(&args, temp).expect("valid flags");
        assert_eq!(
            parsed,
            Some(Incoming {
                from: 4242,
                below: 77,
                frame: launch().frame,
                dir: temp.join("conn-handover-4242-0123456789abcdef"),
                prewarm: false,
            })
        );
    }

    #[test]
    fn a_prewarm_launch_carries_its_flag_without_a_value() {
        let prewarm = Launch {
            prewarm: true,
            ..launch()
        };
        let prior = strings(&["--keep", "--handover-prewarm", "conn://x"]);
        let args = arguments(prior, &prewarm);
        assert_eq!(
            args.iter().filter(|arg| *arg == PREWARM_FLAG).count(),
            1,
            "an earlier prewarm flag is dropped, without eating the next argument"
        );
        assert!(args.contains(&"conn://x".to_owned()));
        assert_eq!(args.last().map(String::as_str), Some(PREWARM_FLAG));
        let parsed = Incoming::parse(&args, Path::new("/tmp"))
            .expect("valid flags")
            .expect("a handover");
        assert!(parsed.prewarm);
        let click = Incoming::parse(&arguments(Vec::new(), &launch()), Path::new("/tmp"))
            .expect("valid flags")
            .expect("a handover");
        assert!(!click.prewarm, "a click's launch is no pre-warm");

        let mut repeated = args;
        repeated.push(PREWARM_FLAG.to_owned());
        assert!(Incoming::parse(&repeated, Path::new("/tmp")).is_err());
        let mut valued = arguments(Vec::new(), &launch());
        valued.push("--handover-prewarm=1".to_owned());
        assert!(Incoming::parse(&valued, Path::new("/tmp")).is_err());
        assert!(
            Incoming::parse(&strings(&[PREWARM_FLAG]), Path::new("/tmp")).is_err(),
            "the prewarm flag alone names no outgoing app"
        );
    }

    #[test]
    fn activation_is_handed_over_only_when_go_and_the_live_app_are_active() {
        let mut asked = Vec::new();
        let mut activate = |pid: u32| {
            asked.push(pid);
            true
        };
        assert_eq!(hand_activation_to(9, false, true, &mut activate), None);
        assert_eq!(
            hand_activation_to(9, true, false, &mut activate),
            None,
            "the outgoing app lost the foreground since: nothing is activated"
        );
        assert_eq!(hand_activation_to(9, true, true, &mut activate), Some(true));
        assert_eq!(asked, vec![9]);
    }

    #[test]
    fn only_an_exclusive_app_may_start_a_new_copy() {
        let state = TestHandover::outgoing();
        assert!(exclusive(), "a normal app owns itself");
        set_handed_over(true);
        assert!(!exclusive(), "an app that handed over starts nothing");
        drop(state);

        let state = TestHandover::prewarmed();
        assert!(prewarmed() && is_prewarm());
        assert!(
            !exclusive(),
            "a pre-warmed guest never starts a nested guest"
        );
        mark_taken_over();
        assert!(!prewarmed());
        assert!(!exclusive(), "the old process still runs");
        mark_outgoing_gone();
        assert!(exclusive(), "alone, the new copy owns the app");
        assert!(mark_promoted() && !mark_promoted() && promoted());
        drop(state);

        let _state = TestHandover::incoming();
        assert!(!exclusive() && !prewarmed(), "a click's guest is quiet too");
    }

    #[test]
    fn no_handover_flags_is_a_normal_launch() {
        let args = strings(&["--foo", "conn://x"]);
        assert_eq!(Incoming::parse(&args, Path::new("/tmp")), Ok(None));
    }

    #[test]
    fn incoming_rejects_bad_flags() {
        let good = arguments(Vec::new(), &launch());
        let with = |flag: &str, value: &str| {
            let mut args = good.clone();
            let index = args
                .iter()
                .position(|arg| arg == flag)
                .expect("flag present");
            args[index + 1] = value.to_owned();
            Incoming::parse(&args, Path::new("/tmp"))
        };
        for pid in ["0", "-3", "abc", ""] {
            assert!(with(FROM_FLAG, pid).is_err(), "pid {pid:?}");
        }
        for nonce in ["", "../foo", "ab/cd", "..", "xyz", "0123456789abcdefg"] {
            assert!(with(NONCE_FLAG, nonce).is_err(), "nonce {nonce:?}");
        }
        for frame in [
            "NaN,0,10,10",
            "0,inf,10,10",
            "0,0,0,10",
            "0,0,10,-1",
            "0,0,10",
            "0,0,10,10,1",
            "0,0,inf,10",
        ] {
            assert!(with(FRAME_FLAG, frame).is_err(), "frame {frame:?}");
        }
        assert!(with(BELOW_FLAG, "0").is_err());

        let mut missing = good.clone();
        missing.truncate(missing.len() - 2);
        assert!(Incoming::parse(&missing, Path::new("/tmp")).is_err());
        let mut repeated = good.clone();
        repeated.extend(strings(&["--handover-from", "9"]));
        assert!(Incoming::parse(&repeated, Path::new("/tmp")).is_err());
        let mut unknown = good;
        unknown.extend(strings(&["--handover-what", "9"]));
        assert!(Incoming::parse(&unknown, Path::new("/tmp")).is_err());
        assert!(Incoming::parse(&strings(&["--handover-from"]), Path::new("/tmp")).is_err());
    }

    #[test]
    fn can_hand_over_only_a_plain_shown_window() {
        for visible in [false, true] {
            for miniaturized in [false, true] {
                for fullscreen in [false, true] {
                    for hidden in [false, true] {
                        assert_eq!(
                            can_hand_over(visible, miniaturized, fullscreen, hidden),
                            visible && !miniaturized && !fullscreen && !hidden,
                            "{visible} {miniaturized} {fullscreen} {hidden}"
                        );
                    }
                }
            }
        }
        assert!(can_hand_over(true, false, false, false));
    }

    #[test]
    fn readiness_waits_for_history_unless_loading_takes_too_long() {
        let soon = Duration::from_millis(100);
        assert!(!is_ready(soon, false, false), "not settled");
        assert!(
            !is_ready(soon, true, true),
            "a destination or flight is pending"
        );
        assert!(is_ready(soon, true, false), "settled and idle");
        assert!(is_ready(LOAD_TIMEOUT, false, true), "the load timeout wins");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn channel_is_private_and_files_are_written_whole() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = channel_dir(temp.path(), 7, "ab12");
        create_channel(&dir).expect("create");
        let mode = std::fs::metadata(&dir).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert!(
            create_channel(&dir).is_err(),
            "an existing folder is refused"
        );

        write_message(&dir, READY, &Pid { pid: 99 }).expect("write");
        let mode = std::fs::metadata(dir.join(READY))
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(read_message::<Pid>(&dir, READY), Some(Pid { pid: 99 }));
        assert!(!dir.join(format!(".{READY}.tmp")).exists());
        assert_eq!(read_message::<Pid>(&dir, DONE), None);
        assert!(write_file(&dir, "../escape", b"x").is_err());

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(
            verify_channel(&dir).is_err(),
            "a folder others can read is refused"
        );
        assert_eq!(read_message::<Pid>(&dir, READY), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn symlinks_are_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let real = channel_dir(temp.path(), 7, "aa");
        create_channel(&real).expect("create");
        write_message(&real, READY, &Pid { pid: 1 }).expect("write");
        let link = channel_dir(temp.path(), 7, "bb");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        assert!(verify_channel(&link).is_err());
        assert_eq!(read_message::<Pid>(&link, READY), None);
        assert!(write_message(&link, GO, &Go::default()).is_err());

        std::os::unix::fs::symlink(real.join(READY), real.join(DONE)).expect("file symlink");
        assert_eq!(
            read_message::<Pid>(&real, DONE),
            None,
            "a file symlink is refused"
        );
    }

    #[test]
    fn go_round_trips_and_tolerates_missing_fields() {
        let go = Go {
            active: true,
            frame: Some(launch().frame),
            selected_thread_id: Some("thread-1".to_owned()),
            selected_environment: Some("env".to_owned()),
            reading_positions: vec![SavedReadingPosition {
                environment: "env".to_owned(),
                thread_id: "thread-1".to_owned(),
                item: "item-9".to_owned(),
                offset_px: -40.5,
            }],
            sidebar_scroll_y: Some(-120.0),
            composer_selection: Some(SavedSelection {
                environment: "env".to_owned(),
                thread_id: "thread-1".to_owned(),
                start: 2,
                end: 5,
            }),
            focused_surface: Some(FocusedSurface::Composer),
            handover_nonce: 7,
            pages: vec![cutover::HandoverPageBinding {
                owner: cutover::PageOwner::BrowserTab { tab: 3 },
                page: 11,
                focused: true,
                visible: true,
            }],
            preview_tabs: vec![conn_panel_browser::preview_host::HandoverPreviewTab {
                owner: conn_state::PanelOwner::new("env", "thread-1"),
                browser_tab_id: 3,
                server_tab_id: "server-tab-9".to_owned(),
                environment_id: "env".to_owned(),
            }],
            session: Some(SessionState {
                sidebar_open: Some(false),
                selected_project_id: Some("project-1".to_owned()),
                ..SessionState::default()
            }),
            open_draft_id: Some("draft-1".to_owned()),
            group_windows: Some(group_windows()),
            profile: Some(BoundProfile {
                id: 4,
                first: Some(1),
            }),
        };
        let json = serde_json::to_string(&go).expect("serialize");
        assert_eq!(serde_json::from_str::<Go>(&json).expect("parse"), go);
        assert_eq!(
            serde_json::from_str::<Go>(r#"{"active":false}"#).expect("parse"),
            Go::default()
        );
        assert_eq!(
            serde_json::from_str::<Go>("{}").expect("parse"),
            Go::default()
        );
        // An outgoing app from before the mask was removed still sends `mask_current`.
        assert_eq!(
            serde_json::from_str::<Go>(r#"{"mask_current":true}"#).expect("parse"),
            Go::default()
        );
        // An older outgoing app sends no environment.
        let older =
            serde_json::from_str::<Go>(r#"{"selected_thread_id":"thread-1"}"#).expect("parse");
        assert_eq!(older.selected_thread_id.as_deref(), Some("thread-1"));
        assert_eq!(older.selected_environment, None);
    }

    /// Two groups, the last used one with two panels and the keyboard.
    fn group_windows() -> GroupWindows {
        let mut groups = WindowGroups::new(conn_state::MacSeed::random());
        let mut windows = Vec::new();
        for (kind, below) in [
            (conn_state::RightPanelTab::Device, 81),
            (conn_state::RightPanelTab::Browser, 82),
        ] {
            let group = groups.open_group(kind, None).expect("a group").id().clone();
            windows.insert(
                0,
                GroupWindow {
                    group,
                    below,
                    frame: launch().frame,
                },
            );
        }
        let last = windows[0].group.clone();
        groups
            .open(&last, conn_state::RightPanelTab::Database, None)
            .expect("a panel");
        GroupWindows {
            groups,
            windows,
            parked: Vec::new(),
            key: Some(last),
        }
    }

    #[test]
    fn an_offer_and_go_without_groups_from_an_older_copy_still_parse() {
        let go = serde_json::from_str::<Go>(r#"{"active":true,"pages":[]}"#).expect("parse");
        assert_eq!(go.group_windows, None);
        assert_eq!(go.key_group(), None);
        let offer = serde_json::from_str::<cutover::Offer>(
            r#"{"outgoing":{"pid":5,"start_time":6},"handover_nonce":7,
                "pages":[{"owner":{"kind":"browser_tab","tab":3},"page":11,"visible":true}]}"#,
        )
        .expect("parse");
        assert_eq!(offer.group_windows, None);
        assert_eq!(offer.page_ids(), [11]);
        // With none open nothing is sent, so an older new copy reads what it always did.
        let json = serde_json::to_string(&Go::default()).expect("json");
        assert!(!json.contains("group_windows"), "{json}");

        let offer = cutover::Offer {
            group_windows: Some(group_windows()),
            ..offer
        };
        let json = serde_json::to_string(&offer).expect("json");
        assert_eq!(
            serde_json::from_str::<cutover::Offer>(&json).expect("parse"),
            offer,
            "same ids, order, active panel and frames"
        );
    }

    #[test]
    fn flags_follow_the_handover() {
        let state = TestHandover::outgoing();
        assert!(!waiting() && !outgoing_alive() && saves_allowed());
        set_handed_over(true);
        assert!(handed_over() && !saves_allowed());
        drop(state);

        let _state = TestHandover::incoming();
        assert!(waiting() && outgoing_alive() && !saves_allowed());
        mark_taken_over();
        assert!(
            !waiting() && outgoing_alive() && saves_allowed(),
            "committed, the old app lives"
        );
        mark_outgoing_gone();
        assert!(!outgoing_alive());
    }

    #[cfg(target_os = "macos")]
    fn channel() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = channel_dir(temp.path(), 7, "c0");
        create_channel(&dir).expect("create");
        (temp, dir)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_held_lock_shows_until_its_holder_lets_go() {
        let (_temp, dir) = channel();
        assert!(lock_free(&dir, OUTGOING_LOCK));
        let held = hold_lock(&dir, OUTGOING_LOCK).expect("lock");
        assert!(
            !lock_free(&dir, OUTGOING_LOCK),
            "another open file sees it held"
        );
        assert!(matches!(try_hold_lock(&dir, OUTGOING_LOCK), Ok(None)));
        drop(held);
        assert!(
            lock_free(&dir, OUTGOING_LOCK),
            "closing it (or exiting) lets go"
        );
        // An error other than a missing file (here `EACCES`) never reads as a free lock.
        use std::os::unix::fs::PermissionsExt as _;
        let locked = dir.join(INCOMING_LOCK);
        std::fs::write(&locked, b"").expect("lock file");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        assert!(
            !lock_free(&dir, INCOMING_LOCK),
            "an unopenable lock is not free"
        );
        std::fs::remove_dir_all(&dir).expect("remove");
        assert!(
            lock_free(&dir, INCOMING_LOCK),
            "a removed channel holds nothing"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_is_told_apart_by_its_start_time() {
        let own = process_start_time(std::process::id()).expect("own start time");
        assert!(own > 0);
        assert_eq!(process_start_time(std::process::id()), Some(own));
        assert_eq!(process_start_time(0), None);
        let own_record = Started {
            pid: std::process::id(),
            start_time: own,
        };
        assert!(process_matches(own_record));
        // A record whose start time does not match (or is unknown) is never signalled, even
        // with `SIGKILL` (this process stays).
        for start_time in [own + 1, 0] {
            let other = Started {
                start_time,
                ..own_record
            };
            assert!(!process_matches(other));
            terminate(other, true);
        }
    }

    #[test]
    fn nonces_are_hex_and_differ() {
        let a = new_nonce().expect("random");
        let b = new_nonce().expect("random");
        assert_eq!(a.len(), 16);
        assert!(valid_nonce(&a));
        assert_ne!(a, b);
    }
}
