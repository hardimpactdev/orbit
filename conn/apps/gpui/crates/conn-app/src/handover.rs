//! Click-only invisible handover to an updated bundle (macOS).
//!
//! When the user clicks "Update ready", the outgoing app launches the updated bundle behind its
//! own window (`/usr/bin/open -n -g`). The new copy opens a concealed window at the same frame
//! and loads as a quiet guest: no control socket, outbox, agent panel requests, preview hosting,
//! state writes or Chromium. Once its restored thread has loaded it shows itself under the old
//! window and says READY. The outgoing app writes its last state, then GO with the live delta
//! (frame, activation, selected thread, reading positions, sidebar scroll, composer selection,
//! focus). The new copy reloads that state, takes over the window and says DONE, and the outgoing
//! app hides and quits. Chromium starts in the new copy only after the old process exits, since
//! one process at a time can hold its profile. If the new copy never becomes ready, the outgoing
//! app ends it and stays.
//!
//! The two processes talk through files in a private folder in the user's temporary directory:
//! `conn-handover-<outgoing pid>-<nonce>`, mode `0700`, owned by this user and never a symlink.
//! Every file is written whole (`0600` temporary file, then a rename).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::session_state::{FocusedSurface, SavedReadingPosition, SavedSelection};

/// How long the outgoing app waits for the new copy to say READY.
pub(crate) const READY_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the new copy waits for its restored thread before it says READY anyway.
pub(crate) const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
/// A pause after loading, so the frames behind the window settle before it shows.
pub(crate) const SETTLE_TIME: Duration = Duration::from_millis(250);
/// How long the outgoing app waits for DONE after GO.
pub(crate) const DONE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the new copy waits for the old process to exit before it starts Chromium anyway.
pub(crate) const CEF_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a web panel's placeholder may stay after Chromium is released.
pub(crate) const MASK_TIMEOUT: Duration = Duration::from_secs(10);
/// The message poll.
pub(crate) const POLL: Duration = Duration::from_millis(15);
/// The poll for the old process's exit before Chromium starts.
pub(crate) const CEF_POLL: Duration = Duration::from_millis(50);

/// The outgoing app's process id.
const FROM_FLAG: &str = "--handover-from";
/// Random hex in the channel folder's name, so it cannot be predicted.
const NONCE_FLAG: &str = "--handover-nonce";
/// The outgoing window's number, which the new window orders under.
const BELOW_FLAG: &str = "--handover-below";
/// The outgoing window's AppKit frame: `x,y,width,height` in points, bottom-left origin.
const FRAME_FLAG: &str = "--handover-frame";
const FLAG_PREFIX: &str = "--handover-";

/// The new copy started: [`Pid`].
pub(crate) const STARTED: &str = "started.json";
/// The new copy loaded and shows under the old window: [`Pid`].
pub(crate) const READY: &str = "ready.json";
/// The outgoing app handed over: [`Go`].
pub(crate) const GO: &str = "go.json";
/// The new copy took over: [`Pid`].
pub(crate) const DONE: &str = "done.json";
/// The last frame of the Browser tab or web panel on screen, as a PNG.
pub(crate) const MASK: &str = "right-panel-mask.png";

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

/// A process id message (`started.json`, `ready.json`, `done.json`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pid {
    pub(crate) pid: u32,
}

/// The outgoing app's last word: what changed since the new copy read the saved state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Go {
    /// Whether the outgoing app was the active app, so the new copy activates.
    pub(crate) active: bool,
    pub(crate) frame: Option<Frame>,
    pub(crate) selected_thread_id: Option<String>,
    pub(crate) reading_positions: Vec<SavedReadingPosition>,
    pub(crate) sidebar_scroll_y: Option<f32>,
    pub(crate) composer_selection: Option<SavedSelection>,
    pub(crate) focused_surface: Option<FocusedSurface>,
}

/// What the outgoing app passes the new copy on its command line.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Launch {
    pub(crate) pid: u32,
    pub(crate) nonce: String,
    pub(crate) below: i64,
    pub(crate) frame: Frame,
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
}

impl Incoming {
    /// Reads the handover flags in `args`: `None` without any, an error when one is malformed,
    /// missing or repeated.
    pub(crate) fn parse(args: &[String], temp_dir: &Path) -> Result<Option<Self>, String> {
        let mut from = None;
        let mut nonce = None;
        let mut below = None;
        let mut frame = None;
        let mut seen = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let Some(rest) = arg.strip_prefix(FLAG_PREFIX) else {
                continue;
            };
            seen = true;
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
        }))
    }
}

/// The new copy's command line: `prior` without any earlier handover flags, then this launch's.
pub(crate) fn arguments(prior: impl IntoIterator<Item = String>, launch: &Launch) -> Vec<String> {
    let mut args = Vec::new();
    let mut prior = prior.into_iter();
    while let Some(arg) = prior.next() {
        if arg.starts_with(FLAG_PREFIX) {
            if !arg.contains('=') {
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

/// Encodes premultiplied BGRA pixels (CEF's frame layout) as an RGBA PNG.
pub(crate) fn encode_mask(width: u32, height: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    use image::ImageEncoder as _;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let expected = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(4)?;
    if width == 0 || height == 0 || bgra.len() != expected {
        return None;
    }
    let mut rgba = bgra.to_vec();
    swap_red_blue(&mut rgba);
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::NoFilter)
        .write_image(&rgba, width, height, image::ExtendedColorType::Rgba8)
        .ok()?;
    Some(png)
}

/// Decodes a mask PNG into `(width, height, BGRA pixels)`.
pub(crate) fn decode_mask(png: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let decoded = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()?
        .into_rgba8();
    let (width, height) = decoded.dimensions();
    let mut bgra = decoded.into_raw();
    swap_red_blue(&mut bgra);
    Some((width, height, bgra))
}

/// A mask PNG as an image GPUI draws (GPUI keeps BGRA inside its RGBA buffer).
pub(crate) fn mask_image(png: &[u8]) -> Option<std::sync::Arc<gpui_kit::RenderImage>> {
    let (width, height, bgra) = decode_mask(png)?;
    let buffer = image::RgbaImage::from_raw(width, height, bgra)?;
    Some(std::sync::Arc::new(gpui_kit::RenderImage::new(vec![
        image::Frame::new(buffer),
    ])))
}

fn swap_red_blue(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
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
    /// The new copy took over (GO, or the old process went away first).
    taken_over: AtomicBool,
    /// The outgoing app wrote its last state and handed over; it writes nothing more.
    handed_over: AtomicBool,
    /// The old process exited (or the wait ended): Chromium may start here.
    cef_released: AtomicBool,
    /// Agent panel requests being handled now.
    agent_calls: AtomicUsize,
}

impl Flags {
    const fn new() -> Self {
        Self {
            taken_over: AtomicBool::new(false),
            handed_over: AtomicBool::new(false),
            cef_released: AtomicBool::new(false),
            agent_calls: AtomicUsize::new(0),
        }
    }
}

#[cfg(not(test))]
static FLAGS: Flags = Flags::new();
static INCOMING: OnceLock<Option<Incoming>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_FLAGS: &'static Flags = Box::leak(Box::new(Flags::new()));
    static TEST_INCOMING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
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

fn is_incoming() -> bool {
    #[cfg(test)]
    {
        TEST_INCOMING.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        incoming().is_some()
    }
}

/// Reads this launch's handover flags and, for a handover, tells the outgoing app it started.
/// A launch whose flags cannot be used exits: its outgoing app gave up on it, and stays.
pub(crate) fn announce_start() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let incoming = match Incoming::parse(&args, &std::env::temp_dir()) {
        Ok(None) => None,
        Ok(Some(incoming)) => {
            let started = Pid {
                pid: std::process::id(),
            };
            if let Err(err) = write_message(&incoming.dir, STARTED, &started) {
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

/// This process's handover from an outgoing app, if it is the new copy of one.
pub(crate) fn incoming() -> Option<&'static Incoming> {
    INCOMING.get().and_then(Option::as_ref)
}

/// The new copy has not taken over yet: it is a quiet guest.
pub(crate) fn waiting() -> bool {
    is_incoming() && !flags().taken_over.load(Ordering::Acquire)
}

/// The outgoing app handed over and writes nothing more.
pub(crate) fn handed_over() -> bool {
    flags().handed_over.load(Ordering::Acquire)
}

/// Chromium waits for the old process to exit.
pub(crate) fn cef_deferred() -> bool {
    is_incoming() && !flags().cef_released.load(Ordering::Acquire)
}

/// Whether this process may write its state files (session, drafts, sidebar, panels).
pub(crate) fn saves_allowed() -> bool {
    !waiting() && !handed_over()
}

pub(crate) fn mark_taken_over() {
    flags().taken_over.store(true, Ordering::Release);
}

pub(crate) fn mark_cef_released() {
    flags().cef_released.store(true, Ordering::Release);
}

pub(crate) fn set_handed_over(handed_over: bool) {
    flags().handed_over.store(handed_over, Ordering::Release);
}

/// Agent panel requests being handled now.
pub(crate) fn in_flight_agent_calls() -> usize {
    flags().agent_calls.load(Ordering::Acquire)
}

/// Counts one agent panel request while it is handled, so a handover can wait for it.
#[must_use = "the call counts only while the guard lives"]
pub(crate) struct AgentCallGuard {
    flags: &'static Flags,
}

impl AgentCallGuard {
    pub(crate) fn new() -> Self {
        let flags = flags();
        flags.agent_calls.fetch_add(1, Ordering::AcqRel);
        Self { flags }
    }
}

impl Drop for AgentCallGuard {
    fn drop(&mut self) {
        self.flags.agent_calls.fetch_sub(1, Ordering::AcqRel);
    }
}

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

    /// This thread plays a normal app (or the outgoing one).
    pub(crate) fn outgoing() -> Self {
        Self::reset();
        Self(())
    }

    fn reset() {
        TEST_INCOMING.with(|incoming| incoming.set(false));
        TEST_PANEL_SUBSCRIPTIONS.with(|count| count.set(0));
        let flags = flags();
        flags.taken_over.store(false, Ordering::Release);
        flags.handed_over.store(false, Ordering::Release);
        flags.cef_released.store(false, Ordering::Release);
        flags.agent_calls.store(0, Ordering::Release);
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
    #[cfg(target_os = "macos")]
    mac::conceal(window, frame, below);
    #[cfg(not(target_os = "macos"))]
    let _ = (window, frame, below);
}

/// Shows the new window under window `below`, still click-through.
pub(crate) fn show_under(window: &gpui_kit::Window, below: i64) {
    #[cfg(target_os = "macos")]
    mac::show_under(window, below);
    #[cfg(not(target_os = "macos"))]
    let _ = (window, below);
}

/// Makes the new window a normal window again, at `frame` when given, active when `activate`.
pub(crate) fn take_over(window: &gpui_kit::Window, frame: Option<Frame>, activate: bool) {
    #[cfg(target_os = "macos")]
    mac::take_over(window, frame, activate);
    #[cfg(not(target_os = "macos"))]
    let _ = (window, frame, activate);
}

/// Whether this app is the active app.
pub(crate) fn app_active() -> bool {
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
    #[cfg(target_os = "macos")]
    mac::set_ignores_clicks(true);
}

/// Undoes [`stop_taking_clicks`].
pub(crate) fn take_clicks_again() {
    #[cfg(target_os = "macos")]
    mac::set_ignores_clicks(false);
}

/// Takes every window of this app off screen at once, without animation.
pub(crate) fn hide_all() {
    #[cfg(target_os = "macos")]
    mac::hide_all();
}

/// Whether process `pid` runs.
pub(crate) fn process_alive(pid: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::process_alive(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        false
    }
}

/// Asks process `pid` to end (`SIGTERM`).
pub(crate) fn terminate(pid: u32) {
    #[cfg(target_os = "macos")]
    mac::terminate(pid);
    #[cfg(not(target_os = "macos"))]
    let _ = pid;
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
            let _: () = objc2::msg_send![&*ns_window, setIgnoresMouseEvents: false];
            let _: () = objc2::msg_send![&*ns_window, setAnimationBehavior: ANIMATION_DEFAULT];
            let visible: bool = objc2::msg_send![&*ns_window, isVisible];
            if !visible {
                let _: () =
                    objc2::msg_send![&*ns_window, orderFront: std::ptr::null_mut::<AnyObject>()];
            }
        }
        if !activate {
            return;
        }
        if let Some(app) = ns_app() {
            // SAFETY: `respondsToSelector:` takes a selector and returns a `BOOL`. `activate`
            // (macOS 14, takes nothing) is sent only when the app responds to it, else
            // `activateIgnoringOtherApps:` takes a `BOOL`, as GPUI's own `activate` sends.
            unsafe {
                let cooperative: bool =
                    objc2::msg_send![&*app, respondsToSelector: objc2::sel!(activate)];
                if cooperative {
                    let _: () = objc2::msg_send![&*app, activate];
                } else {
                    let _: () = objc2::msg_send![&*app, activateIgnoringOtherApps: true];
                }
            }
        }
        // SAFETY: `-[NSWindow makeKeyAndOrderFront:]` takes a nullable sender, on a live window
        // on the main thread.
        unsafe {
            let _: () = objc2::msg_send![
                &*ns_window,
                makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()
            ];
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
        let (Some(app), Some(running_class), Ok(pid)) = (
            ns_app(),
            AnyClass::get(c"NSRunningApplication"),
            i32::try_from(pid),
        ) else {
            return;
        };
        // SAFETY: `+[NSRunningApplication runningApplicationWithProcessIdentifier:]` takes a
        // `pid_t` and returns the app or nil. `yieldActivationToApplication:` (macOS 14) takes an
        // `NSRunningApplication` and is sent only when `NSApp` responds to it.
        unsafe {
            let can_yield: bool = objc2::msg_send![
                &*app,
                respondsToSelector: objc2::sel!(yieldActivationToApplication:)
            ];
            if !can_yield {
                return;
            }
            let target: Option<Retained<AnyObject>> = objc2::msg_send![
                running_class,
                runningApplicationWithProcessIdentifier: pid
            ];
            if let Some(target) = target {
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

    pub(super) fn process_alive(pid: u32) -> bool {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        // SAFETY: `kill` with signal 0 sends nothing; it only checks that `pid` (positive, so
        // one process) exists and may be signalled.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    pub(super) fn terminate(pid: u32) {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return;
        };
        if pid <= 0 || pid == libc::pid_t::try_from(std::process::id()).unwrap_or(0) {
            return;
        }
        // SAFETY: `kill` sends `SIGTERM` to one process (`pid` is positive, never this one).
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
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
        }
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn arguments_drop_earlier_handover_flags_and_append_this_launch() {
        let prior = strings(&[
            "--keep",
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
            })
        );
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
    }

    #[test]
    fn agent_call_guard_counts_and_releases_on_unwind() {
        let _state = TestHandover::outgoing();
        assert_eq!(in_flight_agent_calls(), 0);
        let first = AgentCallGuard::new();
        let second = AgentCallGuard::new();
        assert_eq!(in_flight_agent_calls(), 2);
        drop(first);
        assert_eq!(in_flight_agent_calls(), 1);
        drop(second);
        assert_eq!(in_flight_agent_calls(), 0);

        let unwound = std::panic::catch_unwind(|| {
            let _guard = AgentCallGuard::new();
            assert_eq!(in_flight_agent_calls(), 1);
            panic!("the agent call failed");
        });
        assert!(unwound.is_err());
        assert_eq!(in_flight_agent_calls(), 0, "unwinding drops the guard");
    }

    #[test]
    fn flags_follow_the_handover() {
        let state = TestHandover::outgoing();
        assert!(!waiting() && !cef_deferred() && saves_allowed());
        set_handed_over(true);
        assert!(handed_over() && !saves_allowed());
        drop(state);

        let _state = TestHandover::incoming();
        assert!(waiting() && cef_deferred() && !saves_allowed());
        mark_taken_over();
        assert!(!waiting() && cef_deferred() && saves_allowed());
        mark_cef_released();
        assert!(!cef_deferred());
    }

    #[test]
    fn bgra_to_png_round_trip_keeps_red_and_blue_apart() {
        // One red pixel and one blue pixel, as BGRA.
        let bgra = [0, 0, 255, 255, 255, 0, 0, 255];
        let png = encode_mask(2, 1, &bgra).expect("encode");
        let rgba = image::load_from_memory(&png).expect("png").into_rgba8();
        assert_eq!(rgba.get_pixel(0, 0).0, [255, 0, 0, 255], "red stays red");
        assert_eq!(rgba.get_pixel(1, 0).0, [0, 0, 255, 255], "blue stays blue");
        assert_eq!(decode_mask(&png), Some((2, 1, bgra.to_vec())));
        assert!(mask_image(&png).is_some());
        assert_eq!(encode_mask(2, 2, &bgra), None, "a short buffer is refused");
        assert_eq!(encode_mask(0, 0, &[]), None);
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
