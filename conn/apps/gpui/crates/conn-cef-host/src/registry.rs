//! The Persistent Page Registry.
//!
//! Pages belong to the host, not to a connection: a client attaches to a page and detaches from
//! it, and the page lives on until a controller closes or evicts it or the host shuts down. Each
//! page has at most one controller at a time, identified by **both** its connection and its
//! [`ControllerEpoch`]. Every mutating command must come from the controlling connection and carry
//! the current epoch; anything else is refused:
//!
//! | Sender | Epoch | Refusal |
//! | --- | --- | --- |
//! | a read-only connection | any | `NotController` |
//! | anyone else, page without controller | any | `NoController` |
//! | an observer of the page | any | `NotController` |
//! | not attached | the current one | `WrongConnection` |
//! | not attached | any other | `NotController` |
//! | the controller | an older one | `StaleEpoch` |
//!
//! A **read-only connection** (`SetConnectionReadOnly`) may only watch: it may attach as an
//! observer, detach and lift its mode, and nothing else (`CreatePage`, `ShutdownHost`, a
//! controller attach and every page mutation are refused with `NotController`).
//!
//! **Sequenced input.** `Input` and `EditCommand` share the controller's `InputSeq`. The host
//! advances the epoch's last applied input only after the engine took the input, and answers
//! each one with exactly one `InputAck` or `InputRejected` (never a requestless `Rejected`). An
//! input that carries a [`ReplayId`] is applied at most once per page: applied ids are recorded
//! by handover nonce across controller epochs until `FinalizeHandoverReplay` or the page closes,
//! never evicted (a full ledger refuses new ids instead); a replay of a recorded id is
//! acknowledged without reaching the engine.
//!
//! **Input seal.** `SealInput` checks the epoch and that `through` is not above the last applied
//! input, then seals the epoch at once: every later `Input`, `EditCommand` and `Cdp` of it is
//! refused with `InputSealed`. The host answers `InputSealed` only once every direct CDP command
//! of the epoch still in flight has been answered and the backend's barrier
//! ([`PageBackend::seal_barrier`]) confirmed every renderer that input reached has handled it,
//! within [`SEAL_TIMEOUT`]; otherwise `Rejected` (the epoch stays sealed). The next controller
//! epoch starts unsealed.
//!
//! A new controller epoch starts clean: input ordering restarts, CDP subscriptions are dropped,
//! and the previous epoch's emulation overrides are cleared from the view before the new
//! controller's first command.
//!
//! Dialogs and pickers (downloads asking where to save included) hold the page's engine until
//! they are answered, so each one is answered **exactly once**, and never left waiting:
//!
//! - A controller that takes over from another inherits them: they are sent again, and only its
//!   epoch can answer them.
//! - They are cancelled (`answer_dialog(false)`, `answer_picker([])`) when control ends with no
//!   successor (the controller detaches, disconnects or becomes an observer), when the page's
//!   document is replaced, and when the page closes, is evicted or crashes. One that opens while
//!   the page has no controller is cancelled at once.
//! - One the engine dismissed itself ([`BackendEvent::DialogDismissed`]) is forgotten unanswered.
//!
//! Every reply to a dialog or picker that is no longer pending is refused as `StaleReply`.
//!
//! Right-click menus also hold the engine until answered exactly once, but they never outlive
//! the controller they were offered to: a menu is cancelled (and the controller told,
//! `ContextMenuClosed`) when control changes hands or ends, when the document changes, and when
//! the page closes; one that opens with no controller or no document is cancelled at once. A
//! reply must carry the menu's epoch from its controller and name an enabled command. Choosing
//! Inspect never reaches the engine as a menu command: the registry consumes the menu
//! (cancelling it engine-side) and opens or reuses DevTools on the menu's point itself.
//!
//! **DevTools** is a companion page ([`PageBackend::open_devtools`]): a page of its own in the
//! registry, with its own frame ring, input and snapshots, but no authority of its own. Its
//! controller is always its parent's controller, under the parent's epoch; an `Attach` asking
//! for its control is refused. The host announces it to that controller with
//! `DevToolsAttached` *before* its frame ring, on the first open and again on every repeat open
//! (which reuses it). It closes with `CloseDevTools`, with its parent, and whenever the
//! parent's controller epoch ends (takeover, detach, disconnect).
//!
//! Each page also holds per-document secrets: the blob a controller hands a document (at most
//! [`MAX_DOCUMENT_BLOB_BYTES`], in memory only) and the tokens minted for its document-start
//! script templates. They are keyed by `(PageId, DocumentId)`, never logged, never in a snapshot,
//! and wiped when the next document commits. A controller that attaches gets the committed
//! document's blob back in its `Attached`; an observer never does.
//!
//! **Network policies** are checked before the engine sees them. A panel policy
//! ([`NetworkPolicy::Panel`]) is validated and normalized ([`PanelRules`]), needs a persistent
//! profile, and may share that profile only with pages whose panel policy is the same: a rule or
//! unrestricted page and a panel page never share one, whichever came first, because a profile's
//! workers are held to one policy. A page keeps its policy mode for life: `SetPolicy` may replace
//! a rule policy, but may not add or remove a network policy or switch modes. A panel's policy
//! changes only once, one way: an unmounted panel (no mounted origin) may be mounted at a valid
//! origin with the same bridge ([`PanelRules::may_become`]); a bridge change, an unmount or a
//! move to another origin is refused. Pages of one persistent profile always hold exactly the
//! same panel policy, so a `CreatePage` or `SetPolicy` that would make them differ is refused.
//!
//! **Edit commands** reach the engine after the usual epoch check; `Copy` and `Cut` are refused
//! while the page is credential-locked (`CredentialLocked`). **Favicons** reach the page's
//! clients only while the document that declared them is still the committed document and is
//! not credential-locked.
//!
//! Document identity is decided **before** a document exists: the registry arms each page's next
//! main-frame document with its [`DocumentId`] and its document-start scripts, the page policy's
//! own and the token-carrying templates ([`PageBackend::arm_document`]), and the backend injects
//! them before the document's first script. A commit that claimed the current arm takes its id and the tokens of the scripts that
//! ran; any other commit gets a fresh id and no tokens. Each commit re-arms the page.
//!
//! `ExecuteJs` and CDP commands never block the registry loop: each carries a [`Ticket`], and a
//! backend may answer later with [`BackendEvent::JsCompleted`] or [`BackendEvent::CdpCompleted`].
//! Requests still pending when their page closes are answered at once (`DocumentChanged`, or a
//! CDP error), so no client waits forever.
//!
//! **Credential lock.** A `FillCredential` with `lock_document` (any field but `Username`) that
//! passes the registry's checks (epoch, document, an `http`/`https` `expected_origin` equal to the
//! committed origin) locks the page's document *before* the credential leaves the host:
//!
//! 1. The page enters `Provisional { ticket, document, epoch }` and its snapshot says
//!    `credential_locked` before anything else is answered. Its menus are cancelled, its DevTools
//!    closes, and every `ExecuteJs` and CDP request still pending for it is refused
//!    (`CredentialLocked`).
//! 2. The backend seals the page asynchronously ([`PageBackend::begin_credential_lock`]); only a
//!    confirmed seal sends the credential to the renderer. A failed seal locks without writing.
//! 3. The renderer's answer releases the lock (`Unlocked`, published before the result) only
//!    when nothing was written (`DocumentChanged`, `OriginMismatch`, `FieldNotFound`,
//!    `IncompatibleField`) and the page still has the same ticket, document and epoch. Anything
//!    else (written, a partial write, a timeout, a disconnect or takeover in between) leaves it
//!    `Locked { document }`. A late answer never touches another document.
//!
//! Only one fill runs per page; another is `Busy`. While a document is locked (provisionally or
//! not) the host refuses `ExecuteJs` in either world, `OpenDevTools`, Inspect, right-click menus,
//! the `ConnHost` hooks and every CDP method but `Page.enable`, `Page.stopLoading`,
//! `Page.getLayoutMetrics` and a top-level `Page.navigate`; `Navigate` and `Page.navigate` take
//! only exact, already-normalized `http`/`https` URLs ([`locked_navigation_url`]). Console
//! messages reach no one, dialog text is withheld, and CDP events are dropped but for
//! `Page.domContentEventFired` and `Page.loadEventFired`. Input, frames, resizing and a follow-up
//! fill of the same document keep working. The lock ends only when a new top-level document
//! commits (a Chromium error page after a failed load keeps it).
//!
//! At all times, automation's CDP is confined to the page's own target: `Target.*`, `Browser.*`
//! and commands that name another target, session or browser context are refused.
//!
//! The registry does no I/O. [`Registry::handle`] and friends queue [`Outbound`] messages for the
//! daemon to send; frame ring announcements carry a duplicate of the ring's descriptor.

use crate::backend::{
    ArmedScript, BackendEvent, FillReport, FillSpec, PageBackend, PageSpec, RendererTermination,
    Ticket,
};
use crate::panel::PanelRules;
use conn_web::host_page;
use conn_web::ipc::{FrameRingWriter, MAX_DIMENSION};
use conn_web_proto::{
    CdpOutcome, CdpRequest, ClientToHost, CloseReason, ConsoleAction, ConsoleLevel, ConsoleRule,
    ContextMenuEntry, ContextMenuReply, ContextMenuRequest, ControllerEpoch, CredentialField,
    CredentialSecret, CredentialTarget, Cursor, DialogId, DialogKind, DialogReply, DialogRequest,
    DocumentBlob, DocumentCommitted, DocumentId, ExecuteJs, FillCredential, FillCredentialOutcome,
    FrameGeometry, FrameRingAnnouncement, HostToClient, INSPECT_COMMAND_ID, InputEnvelope,
    InputSeq, JsOutcome, LoadingState, MAX_CREDENTIAL_SELECTOR_BYTES, MAX_DOCUMENT_BLOB_BYTES,
    MAX_FRAME_RATE, MenuId, NetworkPolicy, OpaqueBlob, PageId, PagePolicy, PageSnapshot, PickerId,
    PickerMode, PickerReply, PickerRequest, ProfileSelector, RejectReason, ReplayId, RequestId,
    Role, ScriptOrigins, ScriptRunAt, ScriptTokenTemplate,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read as _;
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

/// How long a renderer may take to answer a credential fill.
pub const FILL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a `SealInput` barrier may take before it fails.
pub const SEAL_TIMEOUT: Duration = Duration::from_secs(5);

/// The most replay ids a page records before it is finalized. A full ledger refuses a new
/// replay id rather than forgetting one, which could let a replay apply twice.
pub const MAX_REPLAY_IDS_PER_PAGE: usize = 65_536;

/// CDP methods a credential-locked page still takes (`Page.navigate` only with a checked URL).
const LOCKED_CDP_METHODS: &[&str] = &[
    "Page.enable",
    "Page.navigate",
    "Page.stopLoading",
    "Page.getLayoutMetrics",
];

/// CDP events a credential-locked page still reports.
const LOCKED_CDP_EVENTS: &[&str] = &["Page.domContentEventFired", "Page.loadEventFired"];

/// A page's credential lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CredentialLock {
    Unlocked,
    /// A locking fill was accepted and the page is being sealed, or the fill is in flight.
    Provisional {
        ticket: Ticket,
        document: DocumentId,
        epoch: ControllerEpoch,
    },
    /// Locked until a new top-level document commits.
    Locked {
        document: DocumentId,
    },
}

/// A credential fill accepted for a page.
struct PendingFill {
    ticket: Ticket,
    conn: ConnId,
    req_id: RequestId,
    document: DocumentId,
    origin: String,
    field: CredentialField,
    target: CredentialTarget,
    /// The credential, until it is handed to the backend.
    value: Option<CredentialSecret>,
    /// Make the page's lock flag fixed before writing.
    lock: bool,
}

/// `raw` when a credential-locked page may navigate to it: an absolute `http` or `https` URL with
/// a host and no userinfo, already in the parser's normalized form (so no other parser reads it
/// differently), without whitespace, control characters or backslashes. Everything else
/// (`javascript:`, `data:`, `blob:`, `file:`, `devtools:`, malformed or non-normalized URLs) is
/// refused.
#[must_use]
pub fn locked_navigation_url(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > 8192
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    let web = matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none();
    (web && url.as_str() == raw).then(|| url.as_str().to_owned())
}

/// The serialized origin `raw`, when it is exactly an `http` or `https` tuple origin.
fn web_origin(raw: &str) -> Option<&str> {
    let url = url::Url::parse(raw).ok()?;
    let origin = url.origin();
    (matches!(url.scheme(), "http" | "https")
        && origin.is_tuple()
        && origin.ascii_serialization() == raw)
        .then_some(raw)
}

/// Whether a CDP command addresses something other than the page's own target.
fn crosses_targets(method: &str, params: &serde_json::Value) -> bool {
    method.starts_with("Target.")
        || method.starts_with("Browser.")
        || ["targetId", "sessionId", "browserContextId"]
            .iter()
            .any(|key| params.get(key).is_some())
}

/// The checked parameters of `Page.navigate` on a credential-locked page: a top-level navigation
/// to a [`locked_navigation_url`], nothing else.
fn locked_page_navigate(params: &serde_json::Value) -> Option<serde_json::Value> {
    let object = params.as_object()?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "url" | "transitionType"))
    {
        return None;
    }
    let url = locked_navigation_url(object.get("url")?.as_str()?)?;
    let mut checked = serde_json::Map::new();
    checked.insert("url".into(), serde_json::Value::String(url));
    if let Some(transition) = object.get("transitionType") {
        checked.insert("transitionType".into(), transition.as_str()?.into());
    }
    Some(serde_json::Value::Object(checked))
}

fn fill_outcome(report: FillReport, locked: bool) -> FillCredentialOutcome {
    match report {
        FillReport::Filled => FillCredentialOutcome::Filled { locked },
        FillReport::DocumentChanged => FillCredentialOutcome::DocumentChanged,
        FillReport::OriginMismatch => FillCredentialOutcome::OriginMismatch,
        FillReport::FieldNotFound => FillCredentialOutcome::FieldNotFound,
        FillReport::IncompatibleField => FillCredentialOutcome::IncompatibleField,
        FillReport::InsertFailed => FillCredentialOutcome::InsertFailed,
        FillReport::TimedOut => FillCredentialOutcome::TimedOut,
    }
}

/// A connection, as the daemon numbers them. Never reused within one host.
pub type ConnId = u64;

/// One message for the daemon to send.
#[derive(Debug)]
pub struct Outbound {
    /// The receiving connection.
    pub to: ConnId,
    /// The message.
    pub message: HostToClient,
    /// The descriptor that travels with it (a frame ring's shared memory).
    pub fd: Option<OwnedFd>,
}

/// Mints document tokens. Returns `None` when no randomness is available; the template is then
/// not injected.
pub type TokenSource = Box<dyn FnMut() -> Option<String> + Send>;

/// 16 random bytes from `/dev/urandom` as lowercase hex.
#[must_use]
pub fn random_token() -> Option<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut bytes)
        .ok()?;
    Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

struct Controller {
    conn: ConnId,
    epoch: ControllerEpoch,
    last_input: Option<InputSeq>,
    cdp_domains: BTreeSet<String>,
    /// `SealInput` sealed this epoch: later input, edit commands and CDP are refused.
    sealed: bool,
    /// The `SealInput` barrier in progress.
    seal: Option<PendingSeal>,
}

impl Controller {
    fn new(conn: ConnId, epoch: ControllerEpoch) -> Self {
        Self {
            conn,
            epoch,
            last_input: None,
            cdp_domains: BTreeSet::new(),
            sealed: false,
            seal: None,
        }
    }
}

/// A `SealInput` barrier waiting for the epoch's direct CDP and the backend's barrier.
struct PendingSeal {
    request: RequestId,
    through: InputSeq,
    ticket: Ticket,
    deadline: Instant,
    /// The backend's barrier confirmed.
    backend_done: bool,
}

struct PendingDialog {
    page: PageId,
    document: DocumentId,
    request: DialogRequest,
}

struct PendingPicker {
    page: PageId,
    document: DocumentId,
    request: PickerRequest,
}

/// A right-click menu offered to one controller epoch.
struct PendingMenu {
    page: PageId,
    document: DocumentId,
    conn: ConnId,
    epoch: ControllerEpoch,
    x: f32,
    y: f32,
    /// Its enabled commands.
    enabled: BTreeSet<i32>,
}

/// A request a backend answers later.
struct PendingRequest {
    conn: ConnId,
    request: RequestId,
    page: PageId,
    /// `ExecuteJs` (true) or CDP (false).
    js: bool,
    /// The controller epoch that sent it.
    epoch: ControllerEpoch,
}

/// One sequenced input (`Input` or `EditCommand`) as received.
struct Sequenced {
    conn: ConnId,
    page: PageId,
    epoch: ControllerEpoch,
    seq: InputSeq,
    replay: Option<ReplayId>,
}

/// A page's next document, as armed.
struct Armed {
    document: DocumentId,
    /// Template id, the documents it was armed for, and token, for every armed script.
    tokens: Vec<(String, ScriptOrigins, OpaqueBlob)>,
}

struct Page {
    id: PageId,
    profile: ProfileSelector,
    policy: PagePolicy,
    url: String,
    title: String,
    loading: LoadingState,
    can_go_back: bool,
    can_go_forward: bool,
    document: Option<DocumentId>,
    origin: Option<String>,
    revision: u64,
    /// Raised by one on every committed navigation and every main-frame load failure, attached
    /// or not, so a peer that reattaches can tell whether the document it knew is still current.
    nav_seq: u64,
    last_epoch: u64,
    controller: Option<Controller>,
    observers: BTreeSet<ConnId>,
    ring: FrameRingWriter,
    scale_milli: u32,
    visible: bool,
    devtools_open: bool,
    /// `Emulation.*` overrides the current epoch set.
    emulation: BTreeSet<String>,
    /// The current document's blob.
    blob: Option<(DocumentId, OpaqueBlob)>,
    /// The current document's tokens, by template id.
    tokens: Vec<(DocumentId, String, OpaqueBlob)>,
    templates: BTreeMap<String, ScriptTokenTemplate>,
    /// The next document, armed in the backend.
    armed: Option<Armed>,
    /// The page's open DevTools companion.
    devtools: Option<PageId>,
    /// For a DevTools companion: the page it inspects.
    parent: Option<PageId>,
    /// The cursor the page last asked for.
    cursor: Cursor,
    /// The committed document's credential lock.
    credential: CredentialLock,
    /// The credential fill in progress, if any.
    fill: Option<PendingFill>,
    /// Since when the page has had neither controller nor observer, as last seen by
    /// [`Registry::evict_orphans`]; `None` while attached.
    unattached_since: Option<Instant>,
    /// Applied replay ids, by handover nonce, across controller epochs.
    replays: HashMap<u64, HashSet<u64>>,
}

impl Page {
    fn credential_locked(&self) -> bool {
        self.credential != CredentialLock::Unlocked
    }

    fn snapshot(&self) -> PageSnapshot {
        let ring = self.ring.geometry();
        PageSnapshot {
            page: self.id,
            revision: self.revision,
            nav_seq: self.nav_seq,
            document: self.document,
            url: self.url.clone(),
            origin: self.origin.clone(),
            title: self.title.clone(),
            loading: self.loading,
            can_go_back: self.can_go_back,
            can_go_forward: self.can_go_forward,
            controller_epoch: self.controller.as_ref().map(|c| c.epoch),
            frame: Some(FrameGeometry {
                generation: ring.generation,
                width: ring.width,
                height: ring.height,
                scale_milli: self.scale_milli,
            }),
            devtools_open: self.devtools_open,
            devtools: self.devtools,
            devtools_parent: self.parent,
            credential_locked: self.credential_locked(),
        }
    }

    fn attached(&self) -> impl Iterator<Item = ConnId> + '_ {
        self.controller
            .as_ref()
            .map(|c| c.conn)
            .into_iter()
            .chain(self.observers.iter().copied())
    }

    fn is_attached(&self, conn: ConnId) -> bool {
        self.controller.as_ref().is_some_and(|c| c.conn == conn) || self.observers.contains(&conn)
    }

    fn controller_conn(&self) -> Option<ConnId> {
        self.controller.as_ref().map(|c| c.conn)
    }

    /// The committed document's blob, for its controller.
    fn document_blob(&self) -> Option<DocumentBlob> {
        self.blob
            .as_ref()
            .filter(|(document, _)| Some(*document) == self.document)
            .map(|(document, blob)| DocumentBlob {
                document: *document,
                blob: blob.clone(),
            })
    }

    fn announcement(&self) -> (HostToClient, Option<OwnedFd>) {
        let ring = self.ring.geometry();
        let message = HostToClient::FrameRing(FrameRingAnnouncement {
            page: self.id,
            geometry: FrameGeometry {
                generation: ring.generation,
                width: ring.width,
                height: ring.height,
                scale_milli: self.scale_milli,
            },
        });
        (message, self.ring.fd().try_clone_to_owned().ok())
    }
}

/// The host's pages and who controls them.
pub struct Registry<B> {
    backend: B,
    pages: BTreeMap<PageId, Page>,
    dialogs: BTreeMap<DialogId, PendingDialog>,
    pickers: BTreeMap<PickerId, PendingPicker>,
    menus: BTreeMap<MenuId, PendingMenu>,
    next_page: u64,
    next_document: u64,
    next_ticket: u64,
    pending: BTreeMap<Ticket, PendingRequest>,
    tokens: TokenSource,
    out: Vec<Outbound>,
    /// Where renderer deaths are recorded ([`crate::lifelog`]).
    log: crate::lifelog::HostLog,
    shutting_down: bool,
    fill_timeout: Duration,
    seal_timeout: Duration,
    /// The most replay ids a page records ([`MAX_REPLAY_IDS_PER_PAGE`]; tests lower it).
    replay_ceiling: usize,
    /// Read-only connections.
    read_only: BTreeSet<ConnId>,
}

impl<B> std::fmt::Debug for Registry<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Blobs and tokens never reach `Debug`.
        f.debug_struct("Registry")
            .field("pages", &self.pages.keys().collect::<Vec<_>>())
            .field("dialogs", &self.dialogs.len())
            .field("pickers", &self.pickers.len())
            .field("menus", &self.menus.len())
            .field("pending", &self.pending.len())
            .field("shutting_down", &self.shutting_down)
            .finish_non_exhaustive()
    }
}

/// Who may send a mutating command for a page.
fn authorize(
    page: &Page,
    conn: ConnId,
    epoch: ControllerEpoch,
    read_only: bool,
) -> Result<(), RejectReason> {
    if read_only {
        return Err(RejectReason::NotController);
    }
    match &page.controller {
        None => Err(RejectReason::NoController),
        Some(controller) if controller.conn != conn => Err(
            if page.observers.contains(&conn) || controller.epoch != epoch {
                RejectReason::NotController
            } else {
                RejectReason::WrongConnection
            },
        ),
        Some(controller) if controller.epoch != epoch => Err(RejectReason::StaleEpoch),
        Some(_) => Ok(()),
    }
}

fn valid_profile(profile: &ProfileSelector) -> bool {
    match profile {
        ProfileSelector::Shared | ProfileSelector::Ephemeral => true,
        ProfileSelector::Persistent { name } => {
            (1..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        }
    }
}

/// Checks `policy` for a page in `profile` and returns it with a panel policy's origins
/// normalized. A panel policy needs valid origins and a profile of panels: a persistent one, or
/// an ephemeral one of the page's own. The shared profile of Browser tabs never holds one.
fn checked_policy(profile: &ProfileSelector, mut policy: PagePolicy) -> Option<PagePolicy> {
    if let Some(NetworkPolicy::Panel(panel)) = &policy.network {
        if matches!(profile, ProfileSelector::Shared) {
            return None;
        }
        let rules = PanelRules::new(panel)?;
        policy.network = Some(NetworkPolicy::Panel(rules.to_policy()));
    }
    Some(policy)
}

/// Whether a page whose network policy is `current` may take `next` (both checked): rule
/// policies may be replaced, a panel policy only by itself or by its first mount
/// ([`PanelRules::may_become`]), and nothing else changes.
fn policy_transition_allowed(
    current: Option<&NetworkPolicy>,
    next: Option<&NetworkPolicy>,
) -> bool {
    match (current, next) {
        (None, None) | (Some(NetworkPolicy::Rules(_)), Some(NetworkPolicy::Rules(_))) => true,
        (Some(NetworkPolicy::Panel(current)), Some(NetworkPolicy::Panel(next))) => {
            match (PanelRules::new(current), PanelRules::new(next)) {
                (Some(current), Some(next)) => current.may_become(&next),
                _ => false,
            }
        }
        _ => false,
    }
}

/// The panel policy a page's profile is held to, if any (checked, so normalized).
fn panel_of(policy: &PagePolicy) -> Option<&conn_web_proto::PanelNetworkPolicy> {
    match &policy.network {
        Some(NetworkPolicy::Panel(panel)) => Some(panel),
        _ => None,
    }
}

/// Whether two pages with panel policies `a` and `b` (checked, so normalized; `None` for a page
/// without one) may share a persistent profile, whose cookies, storage and workers they then
/// share:
///
/// - A panel page never shares with a page without a panel policy; rule and unrestricted pages
///   share with each other.
/// - Mounted panel pages share one mounted origin. A page not mounted yet may join, and may
///   mount only there later. Each page keeps a bridge of its own, which the other pages' rules
///   never admit.
/// - A page served by its bridge (`mounted_origin == bridge_origin`) shares only with pages of
///   exactly its policy: its mounted origin *is* its bridge, which every page mounted there
///   would otherwise reach.
fn panels_may_share(
    a: Option<&conn_web_proto::PanelNetworkPolicy>,
    b: Option<&conn_web_proto::PanelNetworkPolicy>,
) -> bool {
    match (a.and_then(PanelRules::new), b.and_then(PanelRules::new)) {
        (None, None) => a.is_none() && b.is_none(),
        (Some(a), Some(b)) if a.serves_itself() || b.serves_itself() => a == b,
        (Some(a), Some(b)) => match (a.mounted(), b.mounted()) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        },
        _ => false,
    }
}

/// The normalized serialized origin of `raw`, for `SetNavigationOrigin`: a tuple origin of a URL
/// with a host and no userinfo.
fn navigation_origin(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    if url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let origin = url.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

fn valid_size(width: u32, height: u32, scale_milli: u32) -> bool {
    (1..=MAX_DIMENSION).contains(&width)
        && (1..=MAX_DIMENSION).contains(&height)
        && (500..=8000).contains(&scale_milli)
}

/// A template runs somewhere, once: an exact origin list names at least one origin, and an
/// any-`https` template runs in main frames only.
fn valid_template(template: &ScriptTokenTemplate) -> bool {
    let runs_somewhere = match &template.origins {
        ScriptOrigins::Exact { origins } => !origins.is_empty(),
        ScriptOrigins::AnyHttps => !template.all_frames,
    };
    runs_somewhere
        && !template.id.is_empty()
        && !template.placeholder.is_empty()
        && template
            .source
            .matches(template.placeholder.as_str())
            .count()
            == 1
}

/// The first console rule that matches decides; with none matching, the message is dropped.
fn console_verdict(
    rules: &[ConsoleRule],
    level: ConsoleLevel,
    origin: Option<&str>,
    message: &str,
) -> ConsoleAction {
    rules
        .iter()
        .find(|rule| {
            (rule.levels.is_empty() || rule.levels.contains(&level))
                && rule.origin.as_deref().is_none_or(|o| Some(o) == origin)
                && rule
                    .message_contains
                    .as_deref()
                    .is_none_or(|needle| message.contains(needle))
        })
        .map_or(ConsoleAction::Drop, |rule| rule.action)
}

impl<B: PageBackend> Registry<B> {
    /// A registry with no pages, minting document tokens from `/dev/urandom`.
    pub fn new(backend: B) -> Self {
        Self::with_token_source(backend, Box::new(random_token))
    }

    /// A registry minting document tokens from `tokens`.
    pub fn with_token_source(backend: B, tokens: TokenSource) -> Self {
        Self {
            backend,
            pages: BTreeMap::new(),
            dialogs: BTreeMap::new(),
            pickers: BTreeMap::new(),
            menus: BTreeMap::new(),
            next_page: 1,
            next_document: 1,
            next_ticket: 1,
            pending: BTreeMap::new(),
            tokens,
            out: Vec::new(),
            log: crate::lifelog::HostLog::disabled(),
            shutting_down: false,
            fill_timeout: FILL_TIMEOUT,
            seal_timeout: SEAL_TIMEOUT,
            replay_ceiling: MAX_REPLAY_IDS_PER_PAGE,
            read_only: BTreeSet::new(),
        }
    }

    /// Records renderer deaths in `log` from now on.
    pub fn set_log(&mut self, log: crate::lifelog::HostLog) {
        self.log = log;
    }

    /// How long a `SealInput` barrier may take (tests shorten it).
    pub fn set_seal_timeout(&mut self, timeout: Duration) {
        self.seal_timeout = timeout;
    }

    /// The most replay ids a page records before it is finalized (tests lower it).
    pub fn set_replay_ceiling(&mut self, ceiling: usize) {
        self.replay_ceiling = ceiling;
    }

    /// Whether `conn` is read-only.
    #[must_use]
    pub fn is_read_only(&self, conn: ConnId) -> bool {
        self.read_only.contains(&conn)
    }

    /// The replay ids `page` holds for `handover_nonce`, sorted.
    #[must_use]
    pub fn replay_ids(&self, page: PageId, handover_nonce: u64) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .pages
            .get(&page)
            .and_then(|p| p.replays.get(&handover_nonce))
            .map(|ids| ids.iter().copied().collect())
            .unwrap_or_default();
        ids.sort_unstable();
        ids
    }

    /// The last input the page's current controller epoch applied.
    #[must_use]
    pub fn last_input(&self, page: PageId) -> Option<InputSeq> {
        self.pages
            .get(&page)
            .and_then(|p| p.controller.as_ref())
            .and_then(|c| c.last_input)
    }

    /// How long the backend may take to answer a credential fill (tests shorten it).
    pub fn set_fill_timeout(&mut self, timeout: Duration) {
        self.fill_timeout = timeout;
    }

    /// Whether `page`'s document is credential-locked (provisionally or not).
    pub fn credential_locked(&self, page: PageId) -> bool {
        self.pages.get(&page).is_some_and(Page::credential_locked)
    }

    fn locked(&self, page: PageId) -> bool {
        self.credential_locked(page)
    }

    /// The backend.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// The backend, mutably (tests).
    #[cfg(test)]
    pub(crate) fn backend_mut_for_tests(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Gives the backend back, for its own shutdown.
    pub fn into_backend(self) -> B {
        self.backend
    }

    /// True once a client asked the host to shut down.
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down
    }

    /// The pages, in id order.
    pub fn page_ids(&self) -> Vec<PageId> {
        self.pages.keys().copied().collect()
    }

    /// A page's current snapshot.
    pub fn snapshot(&self, page: PageId) -> Option<PageSnapshot> {
        self.pages.get(&page).map(Page::snapshot)
    }

    /// Whether the registry holds a blob for `(page, document)`.
    pub fn has_blob(&self, page: PageId, document: DocumentId) -> bool {
        self.pages
            .get(&page)
            .and_then(|p| p.blob.as_ref())
            .is_some_and(|(doc, _)| *doc == document)
    }

    /// How many menus wait for an answer.
    pub fn pending_menus(&self) -> usize {
        self.menus.len()
    }

    /// How many tokens the registry holds for `page`.
    pub fn token_count(&self, page: PageId) -> usize {
        self.pages.get(&page).map_or(0, |p| p.tokens.len())
    }

    /// Takes the messages queued since the last call.
    pub fn take_outbound(&mut self) -> Vec<Outbound> {
        std::mem::take(&mut self.out)
    }

    fn send(&mut self, to: ConnId, message: HostToClient) {
        self.out.push(Outbound {
            to,
            message,
            fd: None,
        });
    }

    fn reject(
        &mut self,
        to: ConnId,
        request: Option<RequestId>,
        page: Option<PageId>,
        reason: RejectReason,
    ) {
        self.send(
            to,
            HostToClient::Rejected {
                request,
                page,
                reason,
            },
        );
    }

    /// Raises the page's revision and sends its snapshot to everyone attached.
    fn publish(&mut self, page: PageId) {
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        p.revision += 1;
        let snapshot = p.snapshot();
        let to: Vec<ConnId> = p.attached().collect();
        for conn in to {
            self.send(conn, HostToClient::Snapshot(snapshot.clone()));
        }
    }

    fn announce_ring_to(&mut self, page: PageId, conns: &[ConnId]) {
        let Some(p) = self.pages.get(&page) else {
            return;
        };
        for &to in conns {
            let (message, fd) = p.announcement();
            self.out.push(Outbound { to, message, fd });
        }
    }

    /// Ends the page's current controller epoch, if any: closes its DevTools companion, cancels
    /// its menus, and clears its emulation (the controller's and the DevTools frontend's) and
    /// per-epoch state. Returns the controller that held it.
    fn end_term(&mut self, page: PageId) -> Option<Controller> {
        let dirty =
            !self.pages.get(&page)?.emulation.is_empty() || self.backend.devtools_emulation(page);
        self.close_devtools(page);
        self.cancel_menus(page);
        let p = self.pages.get_mut(&page)?;
        let mut previous = p.controller.take();
        p.emulation.clear();
        // A barrier still waiting belongs to the epoch that just ended.
        let unanswered = previous
            .as_mut()
            .and_then(|c| c.seal.take().map(|seal| (c.conn, seal.request)));
        // The epoch that asked for a provisional lock is over: the lock can no longer be released
        // early.
        if let CredentialLock::Provisional { document, .. } = p.credential {
            p.credential = CredentialLock::Locked { document };
        }
        if dirty {
            self.backend.reset_emulation(page);
        }
        if let Some((conn, request)) = unanswered {
            self.reject(conn, Some(request), Some(page), RejectReason::StaleEpoch);
        }
        previous
    }

    /// Whether `page` is a DevTools companion.
    fn is_companion(&self, page: PageId) -> bool {
        self.pages.get(&page).is_some_and(|p| p.parent.is_some())
    }

    /// Closes `parent`'s DevTools companion, if it has one.
    fn close_devtools(&mut self, parent: PageId) {
        if let Some(companion) = self.pages.get(&parent).and_then(|p| p.devtools) {
            self.close(companion, CloseReason::Closed);
        }
    }

    /// Cancels the page's menus engine-side, each exactly once, and tells the controller each
    /// was offered to.
    fn cancel_menus(&mut self, page: PageId) {
        let ids: Vec<MenuId> = self
            .menus
            .iter()
            .filter(|(_, m)| m.page == page)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(menu) = self.menus.remove(&id) {
                self.backend.answer_context_menu(page, id, None);
                self.send(menu.conn, HostToClient::ContextMenuClosed { page, id });
            }
        }
    }

    /// Checks a mutating command; on refusal queues `Rejected` and returns `None`.
    fn authorized(
        &mut self,
        conn: ConnId,
        request: Option<RequestId>,
        page: PageId,
        epoch: ControllerEpoch,
    ) -> Option<&mut Page> {
        let verdict = self.verdict(conn, page, epoch);
        match verdict {
            Ok(()) => self.pages.get_mut(&page),
            Err(reason) => {
                self.reject(conn, request, Some(page), reason);
                None
            }
        }
    }

    /// Whether `conn` may mutate `page` under `epoch`.
    fn verdict(
        &self,
        conn: ConnId,
        page: PageId,
        epoch: ControllerEpoch,
    ) -> Result<(), RejectReason> {
        match self.pages.get(&page) {
            None => Err(RejectReason::UnknownPage),
            Some(p) => authorize(p, conn, epoch, self.read_only.contains(&conn)),
        }
    }

    /// Handles one control message from `conn`.
    pub fn handle(&mut self, conn: ConnId, message: ClientToHost) {
        let read_only = self.read_only.contains(&conn);
        match message {
            ClientToHost::CreatePage { request, .. } | ClientToHost::ShutdownHost { request }
                if read_only =>
            {
                self.reject(conn, Some(request), None, RejectReason::NotController);
            }
            ClientToHost::Attach {
                request,
                page,
                role: Role::Controller,
            } if read_only => {
                self.reject(conn, Some(request), Some(page), RejectReason::NotController);
            }
            ClientToHost::SetConnectionReadOnly { request, read_only } => {
                if read_only {
                    self.read_only.insert(conn);
                } else {
                    self.read_only.remove(&conn);
                }
                self.send(
                    conn,
                    HostToClient::ConnectionReadOnlySet { request, read_only },
                );
            }
            ClientToHost::SealInput {
                request,
                page,
                epoch,
                through,
            } => self.seal_input(conn, request, page, epoch, through),
            ClientToHost::FinalizeHandoverReplay {
                request,
                page,
                epoch,
                handover_nonce,
            } => {
                if let Some(p) = self.authorized(conn, Some(request), page, epoch) {
                    p.replays.remove(&handover_nonce);
                    self.send(
                        conn,
                        HostToClient::HandoverReplayFinalized {
                            request,
                            page,
                            handover_nonce,
                        },
                    );
                }
            }
            ClientToHost::CreatePage {
                request,
                url,
                profile,
                policy,
                width,
                height,
                scale_milli,
            } => self.create_page(
                conn,
                request,
                url,
                profile,
                policy,
                (width, height, scale_milli),
            ),
            ClientToHost::Attach {
                request,
                page,
                role,
            } => {
                if role == Role::Controller && self.is_companion(page) {
                    // A companion's authority is its parent's; it cannot be taken on its own.
                    self.reject(
                        conn,
                        Some(request),
                        Some(page),
                        RejectReason::InvalidArgument,
                    );
                } else {
                    self.attach(conn, request, page, role);
                }
            }
            ClientToHost::Detach { page } => self.detach(conn, page),
            ClientToHost::ClosePage { page, epoch } => {
                if self.authorized(conn, None, page, epoch).is_some() {
                    self.close(page, CloseReason::Closed);
                }
            }
            ClientToHost::EvictPage { page, epoch } => {
                if self.authorized(conn, None, page, epoch).is_some() {
                    self.close(page, CloseReason::Evicted);
                }
            }
            // The frontend's document is fixed, and a companion has no DevTools of its own.
            ClientToHost::Navigate { page, .. }
            | ClientToHost::History { page, .. }
            | ClientToHost::SetPolicy { page, .. }
            | ClientToHost::SetNavigationOrigin { page, .. }
            | ClientToHost::SetDocumentBlob { page, .. }
            | ClientToHost::RegisterScriptTemplate { page, .. }
            | ClientToHost::UnregisterScriptTemplate { page, .. }
            | ClientToHost::OpenDevTools { page, .. }
            | ClientToHost::CloseDevTools { page, .. }
                if self.is_companion(page) =>
            {
                self.reject(conn, None, Some(page), RejectReason::InvalidArgument);
            }
            ClientToHost::ShutdownHost { request: _ } => self.shutdown(),
            ClientToHost::Navigate { page, epoch, url } => {
                if self.authorized(conn, None, page, epoch).is_none() {
                    return;
                }
                let url = if self.locked(page) {
                    match locked_navigation_url(&url) {
                        Some(url) => url,
                        None => {
                            self.reject(conn, None, Some(page), RejectReason::CredentialLocked);
                            return;
                        }
                    }
                } else {
                    url
                };
                if let Err(err) = self.backend.navigate(page, &url) {
                    self.backend_failed(conn, None, page, &err);
                }
            }
            ClientToHost::History { page, epoch, delta } => {
                if self.authorized(conn, None, page, epoch).is_some()
                    && let Err(err) = self.backend.history(page, delta)
                {
                    self.backend_failed(conn, None, page, &err);
                }
            }
            ClientToHost::SetPolicy {
                page,
                epoch,
                policy,
            } => {
                let Some(p) = self.authorized(conn, None, page, epoch) else {
                    return;
                };
                // Chromium fixes a view's request hooks when it is made: a page keeps its mode.
                let profile = p.profile.clone();
                let policy = checked_policy(&profile, policy).filter(|policy| {
                    policy_transition_allowed(p.policy.network.as_ref(), policy.network.as_ref())
                });
                // The page's profile admits its new policy beside its other pages.
                let policy =
                    policy.filter(|policy| self.profile_admits(&profile, policy, Some(page)));
                let Some(policy) = policy else {
                    self.reject(conn, None, Some(page), RejectReason::InvalidArgument);
                    return;
                };
                match self.backend.set_policy(page, &policy) {
                    Ok(()) => {
                        if let Some(p) = self.pages.get_mut(&page) {
                            p.policy = policy;
                        }
                        // The next document runs the new policy's scripts, not the old one's.
                        self.arm(page);
                    }
                    Err(err) => self.backend_failed(conn, None, page, &err),
                }
            }
            ClientToHost::SetDocumentBlob {
                page,
                epoch,
                document,
                expected_origin,
                blob,
            } => self.set_blob(conn, page, epoch, document, &expected_origin, blob),
            ClientToHost::ExecuteJs(request) => self.execute_js(conn, request),
            ClientToHost::Input(envelope) => self.input(conn, envelope),
            ClientToHost::Resize {
                page,
                epoch,
                width,
                height,
                scale_milli,
            } => self.resize(conn, page, epoch, (width, height, scale_milli)),
            ClientToHost::SetVisible {
                page,
                epoch,
                visible,
                hidden_mode,
            } => {
                if self.authorized(conn, None, page, epoch).is_some() {
                    match self.backend.set_visible(page, visible, hidden_mode) {
                        Ok(()) => {
                            if let Some(p) = self.pages.get_mut(&page) {
                                p.visible = visible;
                            }
                        }
                        Err(err) => self.backend_failed(conn, None, page, &err),
                    }
                }
            }
            ClientToHost::SetFrameRate {
                page,
                epoch,
                frames_per_second,
            } => {
                if self.authorized(conn, None, page, epoch).is_none() {
                    return;
                }
                if !(1..=MAX_FRAME_RATE).contains(&frames_per_second) {
                    self.reject(conn, None, Some(page), RejectReason::InvalidArgument);
                } else if let Err(err) = self.backend.set_frame_rate(page, frames_per_second) {
                    self.backend_failed(conn, None, page, &err);
                }
            }
            ClientToHost::SetNavigationOrigin {
                page,
                epoch,
                origin,
            } => {
                if self.authorized(conn, None, page, epoch).is_none() {
                    return;
                }
                let origin = match origin.as_deref().map(navigation_origin) {
                    None => None,
                    Some(Some(origin)) => Some(origin),
                    Some(None) => {
                        self.reject(conn, None, Some(page), RejectReason::InvalidArgument);
                        return;
                    }
                };
                if let Err(err) = self.backend.set_navigation_origin(page, origin.as_deref()) {
                    self.backend_failed(conn, None, page, &err);
                }
            }
            ClientToHost::DialogReply(reply) => self.dialog_reply(conn, reply),
            ClientToHost::PickerReply(reply) => self.picker_reply(conn, reply),
            ClientToHost::OpenDevTools {
                page,
                epoch,
                inspect_at,
            } => {
                if inspect_at.is_some_and(|(x, y)| !x.is_finite() || !y.is_finite()) {
                    self.reject(conn, None, Some(page), RejectReason::InvalidArgument);
                } else if self.authorized(conn, None, page, epoch).is_some() {
                    if self.locked(page) {
                        self.reject(conn, None, Some(page), RejectReason::CredentialLocked);
                    } else {
                        self.open_devtools(conn, page, inspect_at);
                    }
                }
            }
            ClientToHost::CloseDevTools { page, epoch } => {
                if self.authorized(conn, None, page, epoch).is_some() {
                    self.close_devtools(page);
                }
            }
            ClientToHost::ContextMenuReply(reply) => self.menu_reply(conn, reply),
            ClientToHost::Cdp(request) => self.cdp(conn, request),
            ClientToHost::CdpSubscribe {
                page,
                epoch,
                domains,
            } => {
                if let Some(p) = self.authorized(conn, None, page, epoch)
                    && let Some(controller) = p.controller.as_mut()
                {
                    controller.cdp_domains = domains.into_iter().collect();
                }
            }
            ClientToHost::RegisterScriptTemplate {
                page,
                epoch,
                template,
            } => {
                if !valid_template(&template) {
                    self.reject(conn, None, Some(page), RejectReason::InvalidArgument);
                } else if let Some(p) = self.authorized(conn, None, page, epoch) {
                    p.templates.insert(template.id.clone(), template);
                    self.arm(page);
                }
            }
            ClientToHost::UnregisterScriptTemplate { page, epoch, id } => {
                if let Some(p) = self.authorized(conn, None, page, epoch) {
                    p.templates.remove(&id);
                    self.arm(page);
                }
            }
            ClientToHost::FillCredential(request) => self.fill_credential(conn, request),
            ClientToHost::EditCommand {
                page,
                epoch,
                command,
                seq,
                replay_id,
            } => {
                let input = Sequenced {
                    conn,
                    page,
                    epoch,
                    seq,
                    replay: replay_id,
                };
                // Copy and Cut could carry a filled credential to the clipboard.
                let locked = command.exposes_selection() && self.locked(page);
                self.sequenced(input, locked, |backend| backend.edit_command(page, command));
            }
        }
    }

    fn input_rejected(&mut self, input: &Sequenced, reason: RejectReason, detail: String) {
        self.send(
            input.conn,
            HostToClient::InputRejected {
                page: input.page,
                epoch: input.epoch,
                seq: input.seq,
                reason,
                detail,
            },
        );
    }

    /// Applies one sequenced input (`Input` or `EditCommand`) through `apply`, answering exactly
    /// one `InputAck` or `InputRejected`. The epoch's last applied input advances, and the
    /// replay id is recorded, only once the backend took it; a replay of a recorded id is
    /// acknowledged without reaching the backend.
    fn sequenced(
        &mut self,
        input: Sequenced,
        credential_locked: bool,
        apply: impl FnOnce(&mut B) -> Result<(), crate::backend::BackendError>,
    ) {
        if let Err(reason) = self.verdict(input.conn, input.page, input.epoch) {
            self.input_rejected(&input, reason, "not the page's controller".into());
            return;
        }
        let Some(p) = self.pages.get(&input.page) else {
            return;
        };
        let Some(controller) = p.controller.as_ref() else {
            return;
        };
        let refusal = if controller.sealed {
            Some((RejectReason::InputSealed, "the epoch's input is sealed"))
        } else if controller.last_input.is_some_and(|last| input.seq <= last) {
            Some((
                RejectReason::OutOfOrderInput,
                "not above the last applied input",
            ))
        } else if credential_locked {
            Some((
                RejectReason::CredentialLocked,
                "the document is credential-locked",
            ))
        } else {
            None
        };
        if let Some((reason, detail)) = refusal {
            self.input_rejected(&input, reason, detail.into());
            return;
        }
        let replayed = input.replay.is_some_and(
            |ReplayId {
                 handover_nonce,
                 seq,
             }| {
                p.replays
                    .get(&handover_nonce)
                    .is_some_and(|ids| ids.contains(&seq))
            },
        );
        let ceiling = self.replay_ceiling;
        let ledger_full = input.replay.is_some()
            && p.replays.values().map(HashSet::len).sum::<usize>() >= ceiling;
        if !replayed && ledger_full {
            self.input_rejected(
                &input,
                RejectReason::InvalidArgument,
                format!("the page already holds {ceiling} unfinalized replay ids"),
            );
            return;
        }
        if !replayed && let Err(err) = apply(&mut self.backend) {
            eprintln!(
                "conn-cef-host: page {}: input {}: {err}",
                input.page.0, input.seq.0
            );
            self.input_rejected(&input, RejectReason::BackendFailed, err.to_string());
            return;
        }
        let Some(p) = self.pages.get_mut(&input.page) else {
            return;
        };
        if let Some(ReplayId {
            handover_nonce,
            seq,
        }) = input.replay
        {
            p.replays.entry(handover_nonce).or_default().insert(seq);
        }
        if let Some(controller) = p.controller.as_mut() {
            controller.last_input = Some(input.seq);
        }
        self.send(
            input.conn,
            HostToClient::InputAck {
                page: input.page,
                seq: input.seq,
            },
        );
    }

    /// Seals the controller's input for its epoch, then answers once the epoch's direct CDP and
    /// the backend's barrier have drained (see the module docs).
    fn seal_input(
        &mut self,
        conn: ConnId,
        request: RequestId,
        page: PageId,
        epoch: ControllerEpoch,
        through: InputSeq,
    ) {
        let Some(p) = self.authorized(conn, Some(request), page, epoch) else {
            return;
        };
        let Some(controller) = p.controller.as_mut() else {
            return;
        };
        if controller.seal.is_some() {
            // One barrier at a time.
            self.reject(
                conn,
                Some(request),
                Some(page),
                RejectReason::InvalidArgument,
            );
            return;
        }
        let last = controller.last_input.unwrap_or(InputSeq(0));
        if through > last {
            self.reject(
                conn,
                Some(request),
                Some(page),
                RejectReason::OutOfOrderInput,
            );
            return;
        }
        controller.sealed = true;
        let cdp_pending = self.cdp_in_flight(page, epoch);
        if through == InputSeq(0) && last == InputSeq(0) && !cdp_pending {
            self.send(
                conn,
                HostToClient::InputSealed {
                    request,
                    page,
                    epoch,
                    through,
                },
            );
            return;
        }
        let ticket = self.ticket();
        let timeout = self.seal_timeout;
        let backend_done = match self.backend.seal_barrier(ticket, page, timeout) {
            None => false,
            Some(Ok(())) => true,
            Some(Err(err)) => {
                self.backend_failed(conn, Some(request), page, &err);
                return;
            }
        };
        if let Some(controller) = self
            .pages
            .get_mut(&page)
            .and_then(|p| p.controller.as_mut())
        {
            controller.seal = Some(PendingSeal {
                request,
                through,
                ticket,
                deadline: Instant::now() + timeout,
                backend_done,
            });
        }
        self.advance_seal(page);
    }

    /// Whether a direct CDP command of `(page, epoch)` still waits for its answer.
    fn cdp_in_flight(&self, page: PageId, epoch: ControllerEpoch) -> bool {
        self.pending
            .values()
            .any(|pending| !pending.js && pending.page == page && pending.epoch == epoch)
    }

    /// Answers the page's barrier once everything it waits for drained.
    fn advance_seal(&mut self, page: PageId) {
        let Some((conn, epoch)) = self
            .pages
            .get(&page)
            .and_then(|p| p.controller.as_ref())
            .filter(|c| c.seal.as_ref().is_some_and(|seal| seal.backend_done))
            .map(|c| (c.conn, c.epoch))
        else {
            return;
        };
        if self.cdp_in_flight(page, epoch) {
            return;
        }
        let Some(seal) = self
            .pages
            .get_mut(&page)
            .and_then(|p| p.controller.as_mut())
            .and_then(|c| c.seal.take())
        else {
            return;
        };
        self.send(
            conn,
            HostToClient::InputSealed {
                request: seal.request,
                page,
                epoch,
                through: seal.through,
            },
        );
    }

    fn seal_barrier_done(&mut self, ticket: Ticket, outcome: Result<(), String>) {
        let Some(page) = self.pages.values().find_map(|p| {
            p.controller
                .as_ref()
                .and_then(|c| c.seal.as_ref())
                .filter(|seal| seal.ticket == ticket)
                .map(|_| p.id)
        }) else {
            return;
        };
        match outcome {
            Ok(()) => {
                if let Some(seal) = self
                    .pages
                    .get_mut(&page)
                    .and_then(|p| p.controller.as_mut())
                    .and_then(|c| c.seal.as_mut())
                {
                    seal.backend_done = true;
                }
                self.advance_seal(page);
            }
            Err(err) => {
                eprintln!("conn-cef-host: page {}: input seal: {err}", page.0);
                self.fail_seal(page);
            }
        }
    }

    /// Refuses the page's barrier; the epoch stays sealed.
    fn fail_seal(&mut self, page: PageId) {
        let Some((conn, seal)) = self
            .pages
            .get_mut(&page)
            .and_then(|p| p.controller.as_mut())
            .and_then(|c| c.seal.take().map(|seal| (c.conn, seal)))
        else {
            return;
        };
        self.reject(
            conn,
            Some(seal.request),
            Some(page),
            RejectReason::BackendFailed,
        );
    }

    /// Fails every barrier past its deadline.
    fn expire_seals(&mut self, now: Instant) {
        let due: Vec<PageId> = self
            .pages
            .values()
            .filter(|p| {
                p.controller
                    .as_ref()
                    .and_then(|c| c.seal.as_ref())
                    .is_some_and(|seal| seal.deadline <= now)
            })
            .map(|p| p.id)
            .collect();
        for page in due {
            eprintln!("conn-cef-host: page {}: input seal timed out", page.0);
            self.fail_seal(page);
        }
    }

    fn backend_failed(
        &mut self,
        conn: ConnId,
        request: Option<RequestId>,
        page: PageId,
        err: &crate::backend::BackendError,
    ) {
        eprintln!("conn-cef-host: page {}: {err}", page.0);
        self.reject(conn, request, Some(page), RejectReason::BackendFailed);
    }

    fn create_page(
        &mut self,
        conn: ConnId,
        request: RequestId,
        url: String,
        profile: ProfileSelector,
        policy: PagePolicy,
        (width, height, scale_milli): (u32, u32, u32),
    ) {
        let policy = checked_policy(&profile, policy);
        let Some(policy) = policy.filter(|policy| {
            !self.shutting_down
                && valid_profile(&profile)
                && valid_size(width, height, scale_milli)
                && self.profile_admits(&profile, policy, None)
        }) else {
            self.reject(conn, Some(request), None, RejectReason::InvalidArgument);
            return;
        };
        let id = PageId(self.next_page);
        let ring = match FrameRingWriter::create(width, height, 1) {
            Ok(ring) => ring,
            Err(err) => {
                eprintln!("conn-cef-host: frame ring for page {}: {err}", id.0);
                self.reject(conn, Some(request), None, RejectReason::BackendFailed);
                return;
            }
        };
        let spec = PageSpec {
            url: &url,
            profile: &profile,
            policy: &policy,
            width,
            height,
            scale_milli,
        };
        if let Err(err) = self.backend.create_page(id, spec) {
            eprintln!("conn-cef-host: create page {}: {err}", id.0);
            self.reject(conn, Some(request), None, RejectReason::BackendFailed);
            return;
        }
        self.next_page += 1;
        let page = Page {
            id,
            profile,
            policy,
            url,
            title: String::new(),
            loading: LoadingState::Loading { progress: 0.0 },
            can_go_back: false,
            can_go_forward: false,
            document: None,
            origin: None,
            revision: 1,
            nav_seq: 0,
            last_epoch: 1,
            controller: Some(Controller::new(conn, ControllerEpoch(1))),
            observers: BTreeSet::new(),
            ring,
            scale_milli,
            visible: true,
            devtools_open: false,
            emulation: BTreeSet::new(),
            blob: None,
            tokens: Vec::new(),
            templates: BTreeMap::new(),
            armed: None,
            devtools: None,
            parent: None,
            cursor: Cursor::Default,
            credential: CredentialLock::Unlocked,
            fill: None,
            unattached_since: None,
            replays: HashMap::new(),
        };
        let snapshot = page.snapshot();
        self.pages.insert(id, page);
        self.arm(id);
        self.send(
            conn,
            HostToClient::Attached {
                request,
                role: Role::Controller,
                epoch: Some(ControllerEpoch(1)),
                snapshot,
                document_blob: None,
            },
        );
        self.announce_ring_to(id, &[conn]);
        self.send_cursor(id, conn);
    }

    /// Whether a page with `policy` (checked) may live in `profile` beside its other pages
    /// (all but `except`, the page taking the policy), as [`panels_may_share`] says for each of
    /// them. Only a persistent profile is shared: an ephemeral profile is the page's own, and the
    /// shared profile never holds a panel ([`checked_policy`]). DevTools companions hold no
    /// policy of their own and are not counted.
    fn profile_admits(
        &self,
        profile: &ProfileSelector,
        policy: &PagePolicy,
        except: Option<PageId>,
    ) -> bool {
        if !matches!(profile, ProfileSelector::Persistent { .. }) {
            return true;
        }
        let panel = panel_of(policy);
        self.pages
            .values()
            .filter(|p| p.parent.is_none() && &p.profile == profile && Some(p.id) != except)
            .all(|p| panels_may_share(panel_of(&p.policy), panel))
    }

    /// Sends `conn` the page's current cursor.
    fn send_cursor(&mut self, page: PageId, conn: ConnId) {
        if let Some(cursor) = self.pages.get(&page).map(|p| p.cursor) {
            self.send(conn, HostToClient::CursorChanged { page, cursor });
        }
    }

    fn attach(&mut self, conn: ConnId, request: RequestId, page: PageId, role: Role) {
        if !self.pages.contains_key(&page) {
            self.reject(conn, Some(request), Some(page), RejectReason::UnknownPage);
            return;
        }
        let previous = match role {
            Role::Controller => self.end_term(page),
            Role::Observer => {
                let holds_control = self
                    .pages
                    .get(&page)
                    .and_then(Page::controller_conn)
                    .is_some_and(|c| c == conn);
                if holds_control {
                    self.end_term(page)
                } else {
                    None
                }
            }
        };
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        let epoch = match role {
            Role::Controller => {
                p.last_epoch += 1;
                let epoch = ControllerEpoch(p.last_epoch);
                p.observers.remove(&conn);
                p.controller = Some(Controller::new(conn, epoch));
                // The previous controller keeps watching as an observer.
                if let Some(previous) = previous.as_ref().filter(|prev| prev.conn != conn) {
                    p.observers.insert(previous.conn);
                }
                Some(epoch)
            }
            Role::Observer => {
                p.observers.insert(conn);
                None
            }
        };
        p.revision += 1;
        let snapshot = p.snapshot();
        // Only a controller recovers the document's blob; an observer never sees it.
        let document_blob = epoch.and_then(|_| p.document_blob());
        let others: Vec<ConnId> = p.attached().filter(|&c| c != conn).collect();
        if let (Some(previous), Some(epoch)) = (previous.as_ref(), epoch)
            && previous.conn != conn
        {
            self.send(previous.conn, HostToClient::ControlRevoked { page, epoch });
        }
        self.send(
            conn,
            HostToClient::Attached {
                request,
                role,
                epoch,
                snapshot: snapshot.clone(),
                document_blob,
            },
        );
        self.announce_ring_to(page, &[conn]);
        self.send_cursor(page, conn);
        for other in others {
            self.send(other, HostToClient::Snapshot(snapshot.clone()));
        }
        if epoch.is_some() {
            self.route_pending_to_controller(page);
        } else if previous.is_some() {
            // The controller stepped down to observer: no one is left to answer.
            self.cancel_pending(page);
        }
    }

    /// Cancels the page's pending dialogs and pickers in the backend, each exactly once, and
    /// forgets them; later replies to them are stale.
    fn cancel_pending(&mut self, page: PageId) {
        let dialogs: Vec<DialogId> = self
            .dialogs
            .iter()
            .filter(|(_, d)| d.page == page)
            .map(|(id, _)| *id)
            .collect();
        for id in dialogs {
            self.dialogs.remove(&id);
            self.backend.answer_dialog(page, id, false, None);
        }
        let pickers: Vec<PickerId> = self
            .pickers
            .iter()
            .filter(|(_, p)| p.page == page)
            .map(|(id, _)| *id)
            .collect();
        for id in pickers {
            self.pickers.remove(&id);
            self.backend.answer_picker(page, id, &[]);
        }
    }

    /// Sends the controller everything only a controller sees: open dialogs and pickers, and the
    /// current document's tokens.
    fn route_pending_to_controller(&mut self, page: PageId) {
        let Some(p) = self.pages.get(&page) else {
            return;
        };
        let Some(to) = p.controller_conn() else {
            return;
        };
        let mut messages: Vec<HostToClient> = self
            .dialogs
            .values()
            .filter(|d| d.page == page)
            .map(|d| HostToClient::Dialog(d.request.clone()))
            .collect();
        messages.extend(
            self.pickers
                .values()
                .filter(|d| d.page == page)
                .map(|d| HostToClient::Picker(d.request.clone())),
        );
        messages.extend(p.tokens.iter().map(|(document, template, token)| {
            HostToClient::DocumentToken {
                page,
                document: *document,
                template: template.clone(),
                token: token.clone(),
            }
        }));
        for message in messages {
            self.send(to, message);
        }
    }

    fn detach(&mut self, conn: ConnId, page: PageId) {
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        if p.observers.remove(&conn) {
            return;
        }
        if p.parent.is_some() {
            // A companion's control is its parent's: it ends with the parent's epoch.
            return;
        }
        if p.controller_conn() == Some(conn) {
            self.end_term(page);
            // No one is left to answer the page's dialogs and pickers.
            self.cancel_pending(page);
            self.publish(page);
        }
    }

    /// Detaches `conn` from every page; the daemon calls this when a connection closes.
    pub fn disconnected(&mut self, conn: ConnId) {
        self.read_only.remove(&conn);
        let pages: Vec<PageId> = self
            .pages
            .values()
            .filter(|p| p.is_attached(conn))
            .map(|p| p.id)
            .collect();
        for page in pages {
            self.detach(conn, page);
        }
    }

    fn close(&mut self, page: PageId, reason: CloseReason) {
        if !self.pages.contains_key(&page) {
            return;
        }
        // Its DevTools first: the companion inspects nothing once the page is gone.
        self.close_devtools(page);
        // Release what the engine holds for the page before it goes.
        self.cancel_pending(page);
        self.cancel_menus(page);
        let Some(p) = self.pages.remove(&page) else {
            return;
        };
        if let Some(controller) = p.controller.as_ref()
            && let Some(seal) = controller.seal.as_ref()
        {
            self.reject(
                controller.conn,
                Some(seal.request),
                Some(page),
                RejectReason::UnknownPage,
            );
        }
        self.backend.close_page(page, reason);
        p.ring.retire();
        if let Some(parent) = p.parent
            && let Some(parent_page) = self.pages.get_mut(&parent)
            && parent_page.devtools == Some(page)
        {
            parent_page.devtools = None;
            parent_page.devtools_open = false;
            self.publish(parent);
        }
        if let Some(fill) = p.fill.as_ref() {
            self.send(
                fill.conn,
                HostToClient::FillCredentialResult {
                    req_id: fill.req_id,
                    page,
                    outcome: FillCredentialOutcome::DocumentChanged,
                },
            );
        }
        // Nothing more can run in this page: fail its pending requests closed.
        let orphaned: Vec<Ticket> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.page == page)
            .map(|(ticket, _)| *ticket)
            .collect();
        for ticket in orphaned {
            if let Some(pending) = self.pending.remove(&ticket) {
                let message = if pending.js {
                    HostToClient::JsResult {
                        request: pending.request,
                        outcome: JsOutcome::DocumentChanged { current: None },
                    }
                } else {
                    HostToClient::CdpResult {
                        request: pending.request,
                        page,
                        outcome: CdpOutcome::Error {
                            code: -32000,
                            message: "page closed".into(),
                        },
                    }
                };
                self.send(pending.conn, message);
            }
        }
        for conn in p.attached().collect::<Vec<_>>() {
            self.send(conn, HostToClient::PageClosed { page, reason });
        }
    }

    fn ticket(&mut self) -> Ticket {
        let ticket = Ticket(self.next_ticket);
        self.next_ticket += 1;
        ticket
    }

    /// Arms the page's next document with a fresh id, its policy's document-start scripts and
    /// fresh tokens for its templates. A template replaces a policy script of its id.
    fn arm(&mut self, page: PageId) {
        let Some(p) = self.pages.get(&page) else {
            return;
        };
        let templates: Vec<ScriptTokenTemplate> = p.templates.values().cloned().collect();
        let document = DocumentId(self.next_document);
        self.next_document += 1;
        let mut scripts: Vec<ArmedScript> = p
            .policy
            .scripts
            .iter()
            .filter(|script| {
                script.run_at == ScriptRunAt::DocumentStart && !p.templates.contains_key(&script.id)
            })
            .map(|script| ArmedScript {
                id: script.id.clone(),
                source: script.source.clone(),
                world: script.world.clone(),
                origins: ScriptOrigins::Exact {
                    origins: script.origins.clone(),
                },
                all_frames: script.all_frames,
            })
            .collect();
        let mut tokens = Vec::new();
        for template in templates {
            let Some(token) = (self.tokens)() else {
                eprintln!(
                    "conn-cef-host: no randomness for template {:?}; not injected",
                    template.id
                );
                continue;
            };
            let literal = serde_json::Value::String(token.clone()).to_string();
            scripts.push(ArmedScript {
                id: template.id.clone(),
                source: template
                    .source
                    .replacen(template.placeholder.as_str(), &literal, 1),
                world: template.world,
                origins: template.origins.clone(),
                all_frames: template.all_frames,
            });
            tokens.push((
                template.id,
                template.origins,
                OpaqueBlob(token.into_bytes()),
            ));
        }
        let armed = match self.backend.arm_document(page, document, &scripts) {
            Ok(()) => Some(Armed { document, tokens }),
            Err(err) => {
                eprintln!("conn-cef-host: arm page {}: {err}", page.0);
                None
            }
        };
        if let Some(p) = self.pages.get_mut(&page) {
            p.armed = armed;
        }
    }

    fn shutdown(&mut self) {
        self.shutting_down = true;
        for page in self.page_ids() {
            self.close(page, CloseReason::HostShutdown);
        }
    }

    /// Shuts the host down as `ShutdownHost` does, for the daemon's other ways out: every page
    /// closes (`host_shutdown`) and no page can be created after.
    pub fn shut_down(&mut self) {
        self.shutdown();
    }

    /// How many pages exist, DevTools companions included.
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Advances every page's orphan clock to `now` and closes (`evicted`) each page that has had
    /// neither controller nor observer for `grace`. A page that is attached again stops its
    /// clock. DevTools companions close with the page they inspect. Returns the closed pages.
    pub fn evict_orphans(&mut self, now: Instant, grace: Duration) -> Vec<PageId> {
        let mut due = Vec::new();
        for page in self.pages.values_mut() {
            if page.parent.is_some() {
                continue;
            }
            if page.attached().next().is_some() {
                page.unattached_since = None;
                continue;
            }
            let since = *page.unattached_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= grace {
                due.push(page.id);
            }
        }
        for page in &due {
            self.close(*page, CloseReason::Evicted);
        }
        due
    }

    /// Stops every page's orphan clock: while no client is connected none can attach, and the
    /// host's own disconnect grace applies instead.
    pub fn reset_orphan_clocks(&mut self) {
        for page in self.pages.values_mut() {
            page.unattached_since = None;
        }
    }

    /// When the first running orphan clock reaches `grace`.
    #[must_use]
    pub fn next_orphan_deadline(&self, grace: Duration) -> Option<Instant> {
        self.pages
            .values()
            .filter_map(|page| page.unattached_since)
            .min()
            .map(|since| since + grace)
    }

    fn set_blob(
        &mut self,
        conn: ConnId,
        page: PageId,
        epoch: ControllerEpoch,
        document: DocumentId,
        expected_origin: &str,
        blob: OpaqueBlob,
    ) {
        let Some(p) = self.authorized(conn, None, page, epoch) else {
            return;
        };
        // Bounded, and refused whole: the document keeps its previous blob.
        if blob.0.len() > MAX_DOCUMENT_BLOB_BYTES {
            self.reject(conn, None, Some(page), RejectReason::InvalidArgument);
            return;
        }
        if p.document != Some(document) || p.origin.as_deref() != Some(expected_origin) {
            self.reject(conn, None, Some(page), RejectReason::DocumentMismatch);
            return;
        }
        self.backend.set_document_blob(page, document, Some(&blob));
        if let Some(p) = self.pages.get_mut(&page) {
            p.blob = Some((document, blob));
        }
    }

    fn execute_js(&mut self, conn: ConnId, request: ExecuteJs) {
        let ExecuteJs {
            request: id,
            page,
            epoch,
            document,
            expected_origin,
            world,
            source,
            timeout_ms,
        } = request;
        let Some(p) = self.authorized(conn, Some(id), page, epoch) else {
            return;
        };
        if p.credential_locked() {
            self.reject(conn, Some(id), Some(page), RejectReason::CredentialLocked);
            return;
        }
        // The registry's view first; the backend then re-checks document and origin in the
        // renderer, immediately before it runs the script, because a commit the registry has not
        // seen yet may already be on its way.
        let outcome = if p.document != Some(document) {
            Some(JsOutcome::DocumentChanged {
                current: p.document,
            })
        } else if p.origin.as_deref() != Some(expected_origin.as_str()) {
            Some(JsOutcome::OriginMismatch {
                actual: p.origin.clone().unwrap_or_default(),
            })
        } else {
            let ticket = self.ticket();
            let outcome = self.backend.execute_js(
                ticket,
                page,
                document,
                &expected_origin,
                &world,
                &source,
                timeout_ms,
            );
            if outcome.is_none() {
                self.pending.insert(
                    ticket,
                    PendingRequest {
                        conn,
                        request: id,
                        page,
                        js: true,
                        epoch,
                    },
                );
            }
            outcome
        };
        if let Some(outcome) = outcome {
            self.send(
                conn,
                HostToClient::JsResult {
                    request: id,
                    outcome,
                },
            );
        }
    }

    fn js_completed(&mut self, ticket: Ticket, outcome: JsOutcome) {
        let Some(pending) = self.pending.remove(&ticket) else {
            return;
        };
        // The backend knows the document changed, not what the registry calls the new one.
        let outcome = match outcome {
            JsOutcome::DocumentChanged { .. } => JsOutcome::DocumentChanged {
                current: self.pages.get(&pending.page).and_then(|p| p.document),
            },
            other => other,
        };
        self.send(
            pending.conn,
            HostToClient::JsResult {
                request: pending.request,
                outcome,
            },
        );
    }

    fn cdp_completed(&mut self, ticket: Ticket, outcome: CdpOutcome) {
        if let Some(pending) = self.pending.remove(&ticket) {
            self.send(
                pending.conn,
                HostToClient::CdpResult {
                    request: pending.request,
                    page: pending.page,
                    outcome,
                },
            );
            self.advance_seal(pending.page);
        }
    }

    fn input(&mut self, conn: ConnId, envelope: InputEnvelope) {
        let InputEnvelope {
            page,
            epoch,
            seq,
            event,
            replay_id,
        } = envelope;
        let input = Sequenced {
            conn,
            page,
            epoch,
            seq,
            replay: replay_id,
        };
        self.sequenced(input, false, |backend| backend.input(page, &event));
    }

    fn resize(
        &mut self,
        conn: ConnId,
        page: PageId,
        epoch: ControllerEpoch,
        (width, height, scale_milli): (u32, u32, u32),
    ) {
        if self.authorized(conn, None, page, epoch).is_none() {
            return;
        }
        if !valid_size(width, height, scale_milli) {
            self.reject(conn, None, Some(page), RejectReason::InvalidArgument);
            return;
        }
        if let Err(err) = self.backend.resize(page, width, height, scale_milli) {
            self.backend_failed(conn, None, page, &err);
            return;
        }
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        // A resize always allocates a fresh ring: macOS cannot resize shared memory in place.
        match p.ring.resize(width, height) {
            Ok(next) => {
                p.ring = next;
                p.scale_milli = scale_milli;
            }
            Err(err) => {
                eprintln!("conn-cef-host: resize ring for page {}: {err}", page.0);
                self.reject(conn, None, Some(page), RejectReason::BackendFailed);
                return;
            }
        }
        let attached: Vec<ConnId> = p.attached().collect();
        self.announce_ring_to(page, &attached);
        self.publish(page);
    }

    /// Opens `page`'s DevTools companion, or reuses the open one, and announces it to `conn`
    /// (the page's controller) before its frame ring; then inspects `inspect_at`, if given.
    fn open_devtools(&mut self, conn: ConnId, page: PageId, inspect_at: Option<(f32, f32)>) {
        let Some(p) = self.pages.get(&page) else {
            return;
        };
        let Some(epoch) = p.controller.as_ref().map(|c| c.epoch) else {
            return;
        };
        let companion = match p.devtools {
            Some(companion) => companion,
            None => match self.create_companion(conn, page, epoch) {
                Some(companion) => companion,
                None => return,
            },
        };
        let Some(snapshot) = self.pages.get(&companion).map(Page::snapshot) else {
            return;
        };
        self.send(
            conn,
            HostToClient::DevToolsAttached {
                parent: page,
                epoch,
                snapshot,
            },
        );
        self.announce_ring_to(companion, &[conn]);
        self.send_cursor(companion, conn);
        if let Some((x, y)) = inspect_at {
            self.backend.inspect(page, x, y);
        }
    }

    fn create_companion(
        &mut self,
        conn: ConnId,
        parent: PageId,
        epoch: ControllerEpoch,
    ) -> Option<PageId> {
        let p = self.pages.get(&parent)?;
        let geometry = p.ring.geometry();
        let (width, height, scale_milli) = (geometry.width, geometry.height, p.scale_milli);
        let profile = p.profile.clone();
        let id = PageId(self.next_page);
        let ring = match FrameRingWriter::create(width, height, 1) {
            Ok(ring) => ring,
            Err(err) => {
                eprintln!("conn-cef-host: frame ring for DevTools {}: {err}", id.0);
                self.reject(conn, None, Some(parent), RejectReason::BackendFailed);
                return None;
            }
        };
        if let Err(err) = self
            .backend
            .open_devtools(parent, id, width, height, scale_milli)
        {
            self.backend_failed(conn, None, parent, &err);
            return None;
        }
        self.next_page += 1;
        self.pages.insert(
            id,
            Page {
                id,
                profile,
                policy: PagePolicy::default(),
                url: conn_web::host_page::DEVTOOLS_FRONTEND_URL.to_owned(),
                title: String::new(),
                loading: LoadingState::Loading { progress: 0.0 },
                can_go_back: false,
                can_go_forward: false,
                document: None,
                origin: None,
                revision: 1,
                nav_seq: 0,
                last_epoch: epoch.0,
                // The parent's controller, under the parent's epoch: the companion's term is
                // the parent's term, which closes it when it ends.
                controller: Some(Controller::new(conn, epoch)),
                observers: BTreeSet::new(),
                ring,
                scale_milli,
                visible: true,
                devtools_open: false,
                emulation: BTreeSet::new(),
                blob: None,
                tokens: Vec::new(),
                templates: BTreeMap::new(),
                armed: None,
                devtools: None,
                parent: Some(parent),
                cursor: Cursor::Default,
                credential: CredentialLock::Unlocked,
                fill: None,
                unattached_since: None,
                replays: HashMap::new(),
            },
        );
        if let Some(p) = self.pages.get_mut(&parent) {
            p.devtools = Some(id);
            p.devtools_open = true;
        }
        self.publish(parent);
        Some(id)
    }

    fn menu_opened(
        &mut self,
        page: PageId,
        menu: MenuId,
        (x, y): (f32, f32),
        entries: Vec<ContextMenuEntry>,
    ) {
        let held = self.pages.get(&page).and_then(|p| {
            let controller = p.controller.as_ref()?;
            // A locked document offers no menu: no Inspect, copy or cut.
            (!p.credential_locked()).then_some(())?;
            Some((p.document?, controller.conn, controller.epoch))
        });
        let Some((document, conn, epoch)) = held else {
            // No document to hold it, no controller to answer it, or a locked document: cancel
            // it at once.
            self.backend.answer_context_menu(page, menu, None);
            return;
        };
        let enabled = entries
            .iter()
            .filter_map(|entry| match entry {
                ContextMenuEntry::Item {
                    command_id,
                    enabled: true,
                    ..
                } => Some(*command_id),
                _ => None,
            })
            .collect();
        self.menus.insert(
            menu,
            PendingMenu {
                page,
                document,
                conn,
                epoch,
                x,
                y,
                enabled,
            },
        );
        self.send(
            conn,
            HostToClient::ContextMenu(ContextMenuRequest {
                id: menu,
                page,
                document,
                epoch,
                x,
                y,
                entries,
            }),
        );
    }

    fn menu_reply(&mut self, conn: ConnId, reply: ContextMenuReply) {
        let ContextMenuReply { id, epoch, command } = reply;
        let Some(menu) = self.menus.get(&id) else {
            self.reject(conn, None, None, RejectReason::StaleReply);
            return;
        };
        let (page, document, menu_epoch, point) =
            (menu.page, menu.document, menu.epoch, (menu.x, menu.y));
        let Some(p) = self.authorized(conn, None, page, epoch) else {
            return;
        };
        let current = p.document == Some(document) && menu_epoch == epoch;
        let Some(menu) = self.menus.remove(&id) else {
            return;
        };
        if !current {
            // Unreachable while commits and term ends cancel menus; cancel it all the same.
            self.backend.answer_context_menu(page, id, None);
            self.reject(conn, None, Some(page), RejectReason::StaleReply);
            return;
        }
        match command {
            None => self.backend.answer_context_menu(page, id, None),
            Some(command) if !menu.enabled.contains(&command) => {
                self.backend.answer_context_menu(page, id, None);
                self.reject(conn, None, Some(page), RejectReason::InvalidArgument);
            }
            Some(INSPECT_COMMAND_ID) => {
                // Consumed here, never run engine-side: offscreen DevTools on the menu's point.
                self.backend.answer_context_menu(page, id, None);
                self.open_devtools(conn, page, Some(point));
            }
            Some(command) => self.backend.answer_context_menu(page, id, Some(command)),
        }
    }

    fn cdp(&mut self, conn: ConnId, request: CdpRequest) {
        let CdpRequest {
            request: id,
            page,
            epoch,
            method,
            params,
        } = request;
        let Some(p) = self.authorized(conn, Some(id), page, epoch) else {
            return;
        };
        if p.controller.as_ref().is_some_and(|c| c.sealed) {
            self.reject(conn, Some(id), Some(page), RejectReason::InputSealed);
            return;
        }
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        let locked = p.credential_locked();
        // Automation's CDP never leaves the page's own target.
        if crosses_targets(&method, &params) {
            let reason = if locked {
                RejectReason::CredentialLocked
            } else {
                RejectReason::InvalidArgument
            };
            self.reject(conn, Some(id), Some(page), reason);
            return;
        }
        let params = if !locked {
            params
        } else if method == "Page.navigate" {
            match locked_page_navigate(&params) {
                Some(params) => params,
                None => {
                    self.reject(conn, Some(id), Some(page), RejectReason::CredentialLocked);
                    return;
                }
            }
        } else if LOCKED_CDP_METHODS.contains(&method.as_str()) {
            params
        } else {
            self.reject(conn, Some(id), Some(page), RejectReason::CredentialLocked);
            return;
        };
        if method.starts_with("Emulation.") {
            p.emulation.insert(method.clone());
        }
        let ticket = self.ticket();
        match self.backend.cdp(ticket, page, &method, &params) {
            Some(outcome) => self.send(
                conn,
                HostToClient::CdpResult {
                    request: id,
                    page,
                    outcome,
                },
            ),
            None => {
                self.pending.insert(
                    ticket,
                    PendingRequest {
                        conn,
                        request: id,
                        page,
                        js: false,
                        epoch,
                    },
                );
            }
        }
    }

    fn dialog_reply(&mut self, conn: ConnId, reply: DialogReply) {
        let DialogReply {
            id,
            epoch,
            accept,
            text,
        } = reply;
        let Some(pending) = self.dialogs.get(&id) else {
            self.reject(conn, None, None, RejectReason::StaleReply);
            return;
        };
        let (page, document) = (pending.page, pending.document);
        let Some(p) = self.authorized(conn, None, page, epoch) else {
            return;
        };
        if p.document != Some(document) {
            // Unreachable while commits cancel their page's dialogs; cancel it all the same.
            self.dialogs.remove(&id);
            self.backend.answer_dialog(page, id, false, None);
            self.reject(conn, None, Some(page), RejectReason::StaleReply);
            return;
        }
        self.dialogs.remove(&id);
        self.backend
            .answer_dialog(page, id, accept, text.as_deref());
    }

    fn picker_reply(&mut self, conn: ConnId, reply: PickerReply) {
        let PickerReply { id, epoch, paths } = reply;
        let Some(pending) = self.pickers.get(&id) else {
            self.reject(conn, None, None, RejectReason::StaleReply);
            return;
        };
        let (page, document) = (pending.page, pending.document);
        let Some(p) = self.authorized(conn, None, page, epoch) else {
            return;
        };
        if p.document != Some(document) {
            // Unreachable while commits cancel their page's pickers; cancel it all the same.
            self.pickers.remove(&id);
            self.backend.answer_picker(page, id, &[]);
            self.reject(conn, None, Some(page), RejectReason::StaleReply);
            return;
        }
        self.pickers.remove(&id);
        self.backend.answer_picker(page, id, &paths);
    }

    /// Drains the backend's events into snapshots and messages.
    pub fn pump_backend(&mut self) {
        for event in self.backend.poll_events() {
            self.backend_event(event);
        }
        self.expire_seals(Instant::now());
    }

    fn backend_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::DocumentCommitted {
                page,
                commit,
                armed,
                injected,
                url,
                origin,
                can_go_back,
                can_go_forward,
            } => self.document_committed(
                page,
                (commit, armed, &injected),
                url,
                origin,
                (can_go_back, can_go_forward),
            ),
            BackendEvent::TitleChanged { page, title } => {
                if let Some(p) = self.pages.get_mut(&page) {
                    p.title = title;
                    self.publish(page);
                }
            }
            BackendEvent::LoadingChanged { page, loading } => {
                if let Some(p) = self.pages.get_mut(&page) {
                    if matches!(loading, LoadingState::Failed { .. })
                        && !matches!(p.loading, LoadingState::Failed { .. })
                    {
                        p.nav_seq += 1;
                    }
                    p.loading = loading;
                    self.publish(page);
                }
            }
            BackendEvent::DialogOpened { page, dialog, kind } => {
                self.dialog_opened(page, dialog, kind)
            }
            BackendEvent::DialogDismissed { page, dialog } => {
                if self.dialogs.get(&dialog).is_some_and(|d| d.page == page) {
                    self.dialogs.remove(&dialog);
                }
            }
            BackendEvent::PickerOpened {
                page,
                picker,
                mode,
                accept_types,
                default_name,
            } => self.picker_opened(page, picker, mode, accept_types, default_name),
            BackendEvent::ContextMenuOpened {
                page,
                menu,
                x,
                y,
                entries,
            } => self.menu_opened(page, menu, (x, y), entries),
            BackendEvent::ContextMenuDismissed { page, menu } => {
                if self.menus.get(&menu).is_some_and(|m| m.page == page)
                    && let Some(m) = self.menus.remove(&menu)
                {
                    self.send(m.conn, HostToClient::ContextMenuClosed { page, id: menu });
                }
            }
            BackendEvent::Console {
                page,
                level,
                message,
            } => self.console(page, level, &message),
            BackendEvent::CdpEvent {
                page,
                method,
                params,
            } => {
                let Some(p) = self.pages.get(&page) else {
                    return;
                };
                if p.credential_locked() && !LOCKED_CDP_EVENTS.contains(&method.as_str()) {
                    return;
                }
                let domain = method.split('.').next().unwrap_or_default();
                if let Some(controller) = p.controller.as_ref()
                    && controller.cdp_domains.contains(domain)
                {
                    let to = controller.conn;
                    self.send(
                        to,
                        HostToClient::CdpEvent {
                            page,
                            method,
                            params,
                        },
                    );
                }
            }
            BackendEvent::NewTabRequested { page, url } => {
                if let Some(to) = self.pages.get(&page).and_then(Page::controller_conn) {
                    self.send(to, HostToClient::NewTabRequested { page, url });
                }
            }
            BackendEvent::CursorChanged { page, cursor } => {
                let Some(p) = self.pages.get_mut(&page) else {
                    return;
                };
                if p.cursor == cursor {
                    return;
                }
                p.cursor = cursor;
                let to: Vec<ConnId> = p.attached().collect();
                for conn in to {
                    self.send(conn, HostToClient::CursorChanged { page, cursor });
                }
            }
            BackendEvent::ToolbarResponse(response) => {
                // Toolbar data describes the app's internals: the controller's alone.
                if let Some(to) = self
                    .pages
                    .get(&response.page)
                    .and_then(Page::controller_conn)
                {
                    self.send(to, HostToClient::ToolbarResponse(response));
                }
            }
            BackendEvent::Load(event) => {
                let page = match &event {
                    conn_web_proto::LoadEvent::Start { page, .. }
                    | conn_web_proto::LoadEvent::End { page, .. }
                    | conn_web_proto::LoadEvent::Error { page, .. } => *page,
                };
                let Some(p) = self.pages.get_mut(&page) else {
                    return;
                };
                let failed = matches!(
                    event,
                    conn_web_proto::LoadEvent::Error {
                        main_frame: true,
                        ..
                    }
                );
                if failed {
                    p.nav_seq += 1;
                }
                let to: Vec<ConnId> = p.attached().collect();
                for conn in to {
                    self.send(conn, HostToClient::Load(event.clone()));
                }
                if failed {
                    self.publish(page);
                }
            }
            BackendEvent::Favicon {
                page,
                document,
                url,
                png,
            } => {
                let Some(p) = self.pages.get(&page) else {
                    return;
                };
                // Only the committed document's own icon, and never a locked document's.
                if p.credential_locked() || p.document != Some(document) {
                    return;
                }
                let to: Vec<ConnId> = p.attached().collect();
                for conn in to {
                    self.send(
                        conn,
                        HostToClient::Favicon {
                            page,
                            url: url.clone(),
                            png: png.clone(),
                        },
                    );
                }
            }
            BackendEvent::AddressChanged {
                page,
                document,
                url,
                can_go_back,
                can_go_forward,
            } => self.address_changed(page, document, url, (can_go_back, can_go_forward)),
            BackendEvent::Crashed { page, status } => {
                self.log.line(format_args!(
                    "renderer_gone page_id={} status={}",
                    page.0,
                    status.map_or("unknown", RendererTermination::label)
                ));
                self.close(page, CloseReason::Crashed);
            }
            BackendEvent::JsCompleted { ticket, outcome } => self.js_completed(ticket, outcome),
            BackendEvent::CdpCompleted { ticket, outcome } => self.cdp_completed(ticket, outcome),
            BackendEvent::CredentialLockReady {
                page,
                ticket,
                sealed,
            } => self.credential_lock_ready(page, ticket, sealed),
            BackendEvent::FillCompleted { ticket, report } => self.fill_completed(ticket, report),
            BackendEvent::SealBarrierDone { ticket, outcome } => {
                self.seal_barrier_done(ticket, outcome);
            }
        }
    }

    /// A same-document address change (or one shown before the next commit): only for the
    /// committed, unlocked document and its own origin. It moves the address and history state
    /// alone; the document, its origin, `nav_seq`, tokens and blob stay as they are.
    fn address_changed(
        &mut self,
        page: PageId,
        document: DocumentId,
        url: String,
        (can_go_back, can_go_forward): (bool, bool),
    ) {
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        if p.document != Some(document) || p.credential_locked() {
            return;
        }
        let same_origin = url::Url::parse(&url).is_ok_and(|parsed| {
            let origin = parsed.origin();
            origin.is_tuple() && p.origin.as_deref() == Some(origin.ascii_serialization().as_str())
        });
        if !same_origin {
            return;
        }
        let changed =
            p.url != url || p.can_go_back != can_go_back || p.can_go_forward != can_go_forward;
        if changed {
            p.url = url;
            p.can_go_back = can_go_back;
            p.can_go_forward = can_go_forward;
            self.publish(page);
        }
    }

    fn document_committed(
        &mut self,
        page: PageId,
        (commit, armed, injected): (u64, Option<DocumentId>, &[String]),
        url: String,
        origin: String,
        (can_go_back, can_go_forward): (bool, bool),
    ) {
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        // The commit claimed the current arm: it is that document, holding the tokens of the
        // scripts that ran in it. Anything else is a document no token was issued for.
        let claimed = match (armed, p.armed.take()) {
            (Some(claimed), Some(current)) if claimed == current.document => Some(current),
            (_, current) => {
                p.armed = current;
                None
            }
        };
        // A token reaches the controller only for a script the backend ran in this document, and
        // only if the document is one its template runs in: the host checks the committed URL
        // again rather than trusting the report alone.
        let (document, tokens) = match claimed {
            Some(Armed { document, tokens }) => (
                document,
                tokens
                    .into_iter()
                    .filter(|(id, origins, _)| {
                        injected.contains(id) && host_page::script_matches(origins, &url)
                    })
                    .map(|(id, _, token)| (document, id, token))
                    .collect(),
            ),
            None => {
                let document = DocumentId(self.next_document);
                self.next_document += 1;
                (document, Vec::new())
            }
        };
        self.backend.bind_document(page, commit, document);
        // Dialogs, pickers and menus of the old document can no longer be answered: cancel them.
        self.cancel_pending(page);
        self.cancel_menus(page);
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        // Only a new top-level document ends a credential lock; Chromium's error page after a
        // failed load keeps it (and can no longer release it early).
        let error_page = url.starts_with("chrome-error:");
        match p.credential {
            CredentialLock::Unlocked => {}
            CredentialLock::Provisional { document, .. } if error_page => {
                p.credential = CredentialLock::Locked { document };
            }
            CredentialLock::Locked { .. } if error_page => {}
            CredentialLock::Provisional { .. } | CredentialLock::Locked { .. } => {
                p.credential = CredentialLock::Unlocked;
                self.backend.end_credential_lock(page);
            }
        }
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        // Wipe the previous document's secrets before anything else sees the new document.
        if let Some((old, _)) = p.blob.take() {
            self.backend.set_document_blob(page, old, None);
        }
        p.tokens.clear();
        p.nav_seq += 1;
        p.document = Some(document);
        p.url.clone_from(&url);
        p.origin = Some(origin.clone());
        p.can_go_back = can_go_back;
        p.can_go_forward = can_go_forward;
        p.loading = LoadingState::Idle;
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        p.tokens = tokens;
        let to: Vec<ConnId> = p.attached().collect();
        let commit = DocumentCommitted {
            page,
            document,
            url,
            origin,
        };
        for conn in to {
            self.send(conn, HostToClient::DocumentCommitted(commit.clone()));
        }
        self.publish(page);
        if let Some(p) = self.pages.get(&page)
            && let Some(to) = p.controller_conn()
        {
            let messages: Vec<HostToClient> = p
                .tokens
                .iter()
                .map(|(document, template, token)| HostToClient::DocumentToken {
                    page,
                    document: *document,
                    template: template.clone(),
                    token: token.clone(),
                })
                .collect();
            for message in messages {
                self.send(to, message);
            }
        }
        if self.pages.get(&page).is_some_and(|p| p.armed.is_none()) {
            self.arm(page);
        }
    }

    fn dialog_opened(&mut self, page: PageId, dialog: DialogId, kind: DialogKind) {
        let Some(p) = self.pages.get(&page) else {
            self.backend.answer_dialog(page, dialog, false, None);
            return;
        };
        let (Some(document), Some(origin), Some(to)) =
            (p.document, p.origin.clone(), p.controller_conn())
        else {
            // No document to hold it, or no controller to answer it: cancel it at once.
            self.backend.answer_dialog(page, dialog, false, None);
            return;
        };
        // A locked document's dialog text could carry its credential: the controller gets the
        // dialog without it.
        let kind = if p.credential_locked() {
            match kind {
                DialogKind::Alert { .. } => DialogKind::Alert {
                    message: String::new(),
                },
                DialogKind::Confirm { .. } => DialogKind::Confirm {
                    message: String::new(),
                },
                DialogKind::Prompt { .. } => DialogKind::Prompt {
                    message: String::new(),
                    default_text: String::new(),
                },
                other @ DialogKind::BeforeUnload { .. } => other,
            }
        } else {
            kind
        };
        let request = DialogRequest {
            id: dialog,
            page,
            document,
            origin,
            kind,
        };
        self.dialogs.insert(
            dialog,
            PendingDialog {
                page,
                document,
                request: request.clone(),
            },
        );
        self.send(to, HostToClient::Dialog(request));
    }

    fn picker_opened(
        &mut self,
        page: PageId,
        picker: PickerId,
        mode: PickerMode,
        accept_types: Vec<String>,
        default_name: Option<String>,
    ) {
        let held = self
            .pages
            .get(&page)
            .and_then(|p| Some((p.document?, p.controller_conn()?)));
        let Some((document, to)) = held else {
            // No document to hold it, or no controller to answer it: cancel it at once.
            self.backend.answer_picker(page, picker, &[]);
            return;
        };
        let request = PickerRequest {
            id: picker,
            page,
            mode,
            accept_types,
            default_name,
        };
        self.pickers.insert(
            picker,
            PendingPicker {
                page,
                document,
                request: request.clone(),
            },
        );
        self.send(to, HostToClient::Picker(request));
    }

    fn console(&mut self, page: PageId, level: ConsoleLevel, message: &str) {
        let Some(p) = self.pages.get(&page) else {
            return;
        };
        let Some(document) = p.document else {
            return;
        };
        // A locked document's console reaches no one, whatever the rules say.
        if p.credential_locked() {
            return;
        }
        let message = match console_verdict(&p.policy.console, level, p.origin.as_deref(), message)
        {
            ConsoleAction::Drop => return,
            ConsoleAction::ForwardRedacted => None,
            ConsoleAction::Forward => Some(message.to_owned()),
        };
        let to: Vec<ConnId> = p.attached().collect();
        for conn in to {
            self.send(
                conn,
                HostToClient::Console {
                    page,
                    document,
                    level,
                    message: message.clone(),
                },
            );
        }
    }

    fn fill_result(
        &mut self,
        conn: ConnId,
        req_id: RequestId,
        page: PageId,
        outcome: FillCredentialOutcome,
    ) {
        self.send(
            conn,
            HostToClient::FillCredentialResult {
                req_id,
                page,
                outcome,
            },
        );
    }

    fn fill_credential(&mut self, conn: ConnId, request: FillCredential) {
        let FillCredential {
            req_id,
            page,
            epoch,
            document,
            expected_origin,
            field,
            target,
            value,
            lock_document,
        } = request;
        let Some(p) = self.authorized(conn, Some(req_id), page, epoch) else {
            return;
        };
        let reject = |reason| FillCredentialOutcome::Rejected { reason };
        let selector_ok = match &target {
            CredentialTarget::Selector(css) => {
                (1..=MAX_CREDENTIAL_SELECTOR_BYTES).contains(&css.len()) && !css.contains('\0')
            }
            CredentialTarget::Auto { .. } => true,
        };
        let early = if p.parent.is_some() || !selector_ok || !value.is_acceptable() {
            Some(reject(RejectReason::InvalidArgument))
        } else if p.fill.is_some() {
            Some(FillCredentialOutcome::Busy)
        } else if p.document != Some(document) {
            Some(FillCredentialOutcome::DocumentChanged)
        } else if web_origin(&expected_origin).is_none()
            || p.origin.as_deref() != Some(expected_origin.as_str())
        {
            Some(FillCredentialOutcome::OriginMismatch)
        } else {
            None
        };
        if let Some(outcome) = early {
            self.fill_result(conn, req_id, page, outcome);
            return;
        }
        let wants_lock = lock_document && field != CredentialField::Username;
        let starts_lock = wants_lock && p.credential == CredentialLock::Unlocked;
        let ticket = self.ticket();
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        p.fill = Some(PendingFill {
            ticket,
            conn,
            req_id,
            document,
            origin: expected_origin,
            field,
            target,
            value: Some(value),
            lock: wants_lock,
        });
        if starts_lock {
            p.credential = CredentialLock::Provisional {
                ticket,
                document,
                epoch,
            };
            self.seal(page);
            self.backend.begin_credential_lock(page, document, ticket);
        } else {
            self.dispatch_fill(page);
        }
    }

    /// Takes everything that could reach a newly locked document off it, and publishes the lock
    /// before anything else is answered.
    fn seal(&mut self, page: PageId) {
        self.publish(page);
        self.cancel_menus(page);
        self.close_devtools(page);
        let cancelled: Vec<Ticket> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.page == page)
            .map(|(ticket, _)| *ticket)
            .collect();
        for ticket in cancelled {
            if let Some(pending) = self.pending.remove(&ticket) {
                self.reject(
                    pending.conn,
                    Some(pending.request),
                    Some(page),
                    RejectReason::CredentialLocked,
                );
            }
        }
        self.advance_seal(page);
    }

    /// Hands the page's accepted fill to the backend.
    fn dispatch_fill(&mut self, page: PageId) {
        let timeout = self.fill_timeout;
        let Some(fill) = self.pages.get_mut(&page).and_then(|p| p.fill.as_mut()) else {
            return;
        };
        let Some(value) = fill.value.take() else {
            return;
        };
        let ticket = fill.ticket;
        let spec = FillSpec {
            page,
            document: fill.document,
            origin: &fill.origin,
            field: fill.field,
            target: &fill.target,
            value: &value,
            lock: fill.lock,
        };
        if let Some(report) = self.backend.fill_credential(ticket, spec, timeout) {
            self.fill_completed(ticket, report);
        }
    }

    fn credential_lock_ready(&mut self, page: PageId, ticket: Ticket, sealed: bool) {
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        let Some(fill) = p.fill.as_ref().filter(|fill| fill.ticket == ticket) else {
            return;
        };
        let (conn, req_id, document) = (fill.conn, fill.req_id, fill.document);
        let current = matches!(
            p.credential,
            CredentialLock::Provisional { ticket: t, document: d, epoch }
                if t == ticket
                    && d == document
                    && p.document == Some(document)
                    && p.controller.as_ref().is_some_and(|c| c.conn == conn && c.epoch == epoch)
        );
        if current && sealed {
            self.dispatch_fill(page);
            return;
        }
        // Nothing was sent: the document moved on, control moved, or the seal failed. The lock
        // holds (a new document already cleared it).
        p.fill = None;
        if let CredentialLock::Provisional { document, .. } = p.credential {
            p.credential = CredentialLock::Locked { document };
            self.publish(page);
        }
        let outcome = if !current {
            match self.pages.get(&page) {
                Some(p) if p.document != Some(document) => FillCredentialOutcome::DocumentChanged,
                _ => FillCredentialOutcome::Rejected {
                    reason: RejectReason::StaleEpoch,
                },
            }
        } else {
            FillCredentialOutcome::InsertFailed
        };
        self.fill_result(conn, req_id, page, outcome);
    }

    fn fill_completed(&mut self, ticket: Ticket, report: FillReport) {
        let Some((page, fill)) = self.pages.iter_mut().find_map(|(id, p)| {
            p.fill
                .as_ref()
                .is_some_and(|fill| fill.ticket == ticket)
                .then(|| p.fill.take().map(|fill| (*id, fill)))
                .flatten()
        }) else {
            return;
        };
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        if let CredentialLock::Provisional {
            ticket: t,
            document,
            epoch,
        } = p.credential
            && t == ticket
        {
            let same = p.document == Some(document)
                && p.controller.as_ref().is_some_and(|c| c.epoch == epoch);
            if report.before_exposure() && same {
                p.credential = CredentialLock::Unlocked;
                self.backend.end_credential_lock(page);
            } else {
                p.credential = CredentialLock::Locked { document };
            }
            self.publish(page);
        }
        let locked = self.locked(page);
        self.fill_result(fill.conn, fill.req_id, page, fill_outcome(report, locked));
    }

    /// Paints every visible page that someone watches and has a new frame into its ring.
    pub fn paint(&mut self) {
        for p in self.pages.values_mut() {
            if !p.visible || p.attached().next().is_none() || !self.backend.has_new_frame(p.id) {
                continue;
            }
            let geometry = p.ring.geometry();
            let (page, backend) = (p.id, &mut self.backend);
            p.ring.write_with(|frame_no, bgra| {
                backend.paint(page, frame_no, geometry.width, geometry.height, bgra);
            });
        }
    }

    /// The generation of a page's current frame ring.
    pub fn ring_generation(&self, page: PageId) -> Option<u64> {
        self.pages.get(&page).map(|p| p.ring.geometry().generation)
    }

    /// The profile a page lives in.
    pub fn profile(&self, page: PageId) -> Option<&ProfileSelector> {
        self.pages.get(&page).map(|p| &p.profile)
    }
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;
