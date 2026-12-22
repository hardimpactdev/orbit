//! A deterministic [`PageBackend`] for offline proof and tests.
//!
//! It renders no web content. Navigations commit at once with the URL's origin; frames are
//! stamped with their number and filled with one byte per frame, so a reader can tell a whole
//! frame from a torn one. A private `Stub` CDP domain lets tests drive and inspect it:
//!
//! - `Stub.state` returns what the backend holds for the page (never blob or token bytes, only
//!   their lengths), including its active emulation overrides, and every dialog and picker answer
//!   of the whole host in order (`answers`), closed pages' included.
//! - `Stub.openDialog { kind, message, default_text, repeat }` and `Stub.openPicker { mode }` open a dialog or picker.
//! - `Stub.dismissDialog { dialog }` dismisses an open dialog engine-side, unanswered.
//! - `Stub.console { level, message, repeat }` logs a console message (`repeat` times its text).
//! - `Stub.emitEvent { method, params }` emits a CDP event; `array_items` or `object_items`
//!   instead builds params of that many entries here, for oversized fixtures.
//! - `Stub.bigResult { bytes }` answers with a result holding that many bytes.
//! - `ExecuteJs` of `stub:big:<bytes>` returns a string of that many bytes.
//! - `Stub.crash` kills the page's renderer.
//! - `Stub.openMenu { x, y }` opens a right-click menu (Back disabled, Reload, Inspect);
//!   `Stub.dismissMenu { menu }` dismisses it engine-side, unanswered.
//! - `Stub.frontendEmulation` records an emulation override set by the page's DevTools
//!   frontend.
//! - `Stub.cursor { cursor }` changes the cursor the page asks for (`"pointer"`, `"text"`, …).
//! - `Stub.toolbar { document, method, url, full, summary }` reports a toolbar response.
//! - `Stub.loadError { url, code, text, main_frame }` reports a failed load.
//! - `Stub.favicon { document, len }` reports a favicon of `len` bytes declared by `document`.
//!
//! Edit commands are recorded in order (`Stub.state`'s `edit_commands`).
//! `Stub.setFrameless { frameless }` makes them fail as on a view without a frame.
//!
//! Input barriers ([`PageBackend::seal_barrier`]) fence every input since the previous one and
//! settle at the next poll; `Stub.state`'s `barriers` lists how many inputs each fenced.
//! `Stub.holdSealBarriers { hold }` holds them until they time out.
//!
//! Every navigation reports its main-frame load start and end (status 200).
//!
//! A DevTools companion ([`PageBackend::open_devtools`]) is a stub page on the frontend URL that
//! remembers its parent; `Stub.state` of the parent lists every point inspected (`inspected`).
//!
//! Credential locks seal at the next poll ([`StubBackend::lock_seals`]) unless held
//! ([`StubBackend::hold_locks`]); fills answer [`StubBackend::fill_answer`] at the next poll
//! unless held ([`StubBackend::hold_fills`]), in which case they time out. The stub never keeps a
//! credential: `Stub.state` lists each fill's field, target kind, lock flag and value length.
//!
//! `Emulation.set*` methods record an override that `Emulation.clear*` or
//! [`PageBackend::reset_emulation`] removes.

use crate::backend::{
    ArmedScript, BackendError, BackendEvent, FillReport, FillSpec, PageBackend, PageSpec,
    RendererTermination, Ticket,
};
use conn_web_proto::{
    CdpOutcome, CloseReason, ConsoleLevel, ContextMenuEntry, Cursor, DialogId, DialogKind,
    DocumentId, EditCommand, FaviconPng, HiddenMode, INSPECT_COMMAND_ID, InputEvent, JsOutcome,
    LoadEvent, LoadingState, MenuId, OpaqueBlob, PageId, PagePolicy, PickerId, PickerMode,
    ScriptWorld, ToolbarResponse,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// The stub menu's Reload command.
pub const STUB_RELOAD_COMMAND: i32 = 103;
/// The stub menu's disabled Back command.
pub const STUB_BACK_COMMAND: i32 = 100;

#[derive(Debug, Default)]
struct StubPage {
    history: Vec<String>,
    index: usize,
    profile: String,
    emulation: BTreeMap<String, Value>,
    blob: Option<(DocumentId, usize)>,
    /// The armed next document.
    armed: Option<(DocumentId, Vec<ArmedScript>)>,
    /// Scripts injected into the current document.
    scripts: Vec<(DocumentId, String)>,
    inputs: u64,
    visible: bool,
    hidden_mode: HiddenMode,
    frame_rate: u32,
    navigation_origin: Option<String>,
    /// The page's network policy, as the registry handed it over.
    network: Option<conn_web_proto::NetworkPolicy>,
    size: (u32, u32, u32),
    answered_dialogs: Vec<(u64, bool)>,
    answered_pickers: Vec<(u64, usize)>,
    /// For a DevTools companion: the page it inspects.
    devtools_of: Option<PageId>,
    /// Points inspected in this page's DevTools.
    inspected: Vec<(f32, f32)>,
    /// Credential locks begun on the page.
    locks_begun: u64,
    /// Whether the page's CDP event gate is closed.
    gated: bool,
    /// Every fill: field, selector or auto, lock flag and value length (never the value).
    fills: Vec<Value>,
    /// Every edit command, in order.
    edit_commands: Vec<EditCommand>,
    /// The page has no frame: edit commands fail, as on a closed or frameless view.
    frameless: bool,
    /// Inputs and edit commands taken since the last input barrier.
    unfenced: u64,
    /// For each input barrier, how many inputs it fenced.
    barriers: Vec<u64>,
}

/// One answer the registry gave the backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StubAnswer {
    /// [`PageBackend::answer_dialog`].
    Dialog {
        /// The page.
        page: PageId,
        /// The dialog.
        dialog: DialogId,
        /// Accepted or cancelled.
        accept: bool,
    },
    /// [`PageBackend::answer_picker`].
    Picker {
        /// The page.
        page: PageId,
        /// The picker.
        picker: PickerId,
        /// How many paths; zero cancelled it.
        paths: usize,
    },
    /// [`PageBackend::answer_context_menu`].
    Menu {
        /// The page.
        page: PageId,
        /// The menu.
        menu: MenuId,
        /// The command run, or `None` when cancelled.
        command: Option<i32>,
    },
}

/// The deterministic backend.
#[derive(Debug, Default)]
pub struct StubBackend {
    pages: BTreeMap<PageId, StubPage>,
    /// Every answer, host-wide, in order.
    answers: Vec<StubAnswer>,
    events: Vec<BackendEvent>,
    next_dialog: u64,
    next_picker: u64,
    next_menu: u64,
    next_commit: u64,
    /// Pages whose DevTools frontend set emulation overrides since their last reset.
    frontend_emulation: BTreeSet<PageId>,
    /// Pages whose first document commits at the next poll, after the registry armed it.
    initial: Vec<PageId>,
    /// Credential locks to report at the next poll.
    pending_locks: Vec<(PageId, Ticket)>,
    /// Fills waiting for their answer, with their deadline.
    pending_fills: Vec<(Ticket, Instant)>,
    /// Report a failed seal instead of a sealed page.
    pub fail_locks: bool,
    /// Never report a lock as sealed or failed.
    pub hold_locks: bool,
    /// Never answer a fill: it times out.
    pub hold_fills: bool,
    /// What a fill reports; `None` reports [`FillReport::Filled`].
    pub fill_answer: Option<FillReport>,
    /// Input barriers waiting for the next poll, with their deadline.
    pending_barriers: Vec<(Ticket, Instant)>,
    /// Never settle an input barrier: it times out.
    pub hold_barriers: bool,
    /// Fail every input barrier.
    pub fail_barriers: bool,
}

fn origin_of(url: &str) -> String {
    url::Url::parse(url).map_or_else(|_| "null".to_owned(), |u| u.origin().ascii_serialization())
}

fn fill_byte(frame_no: u64) -> u8 {
    (frame_no % 251) as u8 + 1
}

/// Checks a stub frame: its first 8 bytes name `frame_no` and every later byte is its fill byte.
#[must_use]
pub fn frame_is_whole(bgra: &[u8], frame_no: u64) -> bool {
    let Some((stamp, body)) = bgra.split_first_chunk::<8>() else {
        return false;
    };
    let fill = fill_byte(frame_no);
    u64::from_le_bytes(*stamp) == frame_no && body.iter().all(|&b| b == fill)
}

fn missing(page: PageId) -> BackendError {
    BackendError(format!("no page {}", page.0))
}

impl StubBackend {
    /// A backend with no pages.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Commits the current history entry, claiming the arm and running its matching scripts.
    fn commit(&mut self, page: PageId) {
        self.next_commit += 1;
        let commit = self.next_commit;
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        let url = p.history.get(p.index).cloned().unwrap_or_default();
        let origin = origin_of(&url);
        self.events.push(BackendEvent::Load(LoadEvent::Start {
            page,
            url: url.clone(),
        }));
        let armed = p.armed.take();
        let document = armed.as_ref().map(|(document, _)| *document);
        p.scripts.clear();
        let mut injected = Vec::new();
        if let Some((document, scripts)) = armed {
            for script in scripts
                .iter()
                .filter(|s| conn_web::host_page::script_matches(&s.origins, &url))
            {
                injected.push(script.id.clone());
                p.scripts.push((document, script.source.clone()));
            }
        }
        self.events.push(BackendEvent::DocumentCommitted {
            page,
            commit,
            armed: document,
            injected,
            origin,
            can_go_back: p.index > 0,
            can_go_forward: p.index + 1 < p.history.len(),
            url: url.clone(),
        });
        self.events.push(BackendEvent::TitleChanged {
            page,
            title: url.clone(),
        });
        self.events.push(BackendEvent::Load(LoadEvent::End {
            page,
            url,
            status: 200,
        }));
    }

    /// Queues `event` as if the page did it.
    pub fn emit(&mut self, event: BackendEvent) {
        self.events.push(event);
    }

    /// Makes the page frameless (edit commands fail) or gives it its frame back.
    pub fn set_frameless(&mut self, page: PageId, frameless: bool) {
        if let Some(p) = self.pages.get_mut(&page) {
            p.frameless = frameless;
        }
    }

    /// For each input barrier of the page, how many inputs it fenced.
    #[must_use]
    pub fn barriers(&self, page: PageId) -> Vec<u64> {
        self.pages
            .get(&page)
            .map(|p| p.barriers.clone())
            .unwrap_or_default()
    }

    /// Every edit command the page received, in order.
    #[must_use]
    pub fn edit_commands(&self, page: PageId) -> Vec<EditCommand> {
        self.pages
            .get(&page)
            .map(|p| p.edit_commands.clone())
            .unwrap_or_default()
    }

    /// Every dialog and picker answer so far, in order.
    #[must_use]
    pub fn answers(&self) -> &[StubAnswer] {
        &self.answers
    }

    /// Opens a dialog on `page`, as its page script would.
    pub fn open_dialog(&mut self, page: PageId, kind: DialogKind) -> DialogId {
        self.next_dialog += 1;
        let dialog = DialogId(self.next_dialog);
        self.events
            .push(BackendEvent::DialogOpened { page, dialog, kind });
        dialog
    }

    /// Opens a picker on `page`, as its page script (or a download) would.
    pub fn open_picker(&mut self, page: PageId, mode: PickerMode) -> PickerId {
        self.next_picker += 1;
        let picker = PickerId(self.next_picker);
        self.events.push(BackendEvent::PickerOpened {
            page,
            picker,
            mode,
            accept_types: Vec::new(),
            default_name: (mode == PickerMode::Save).then(|| "download.bin".to_owned()),
        });
        picker
    }

    /// Opens a right-click menu on `page` at (`x`, `y`), as a right-click would.
    pub fn open_menu(&mut self, page: PageId, x: f32, y: f32) -> MenuId {
        self.next_menu += 1;
        let menu = MenuId(self.next_menu);
        let item = |command_id, label: &str, enabled| ContextMenuEntry::Item {
            command_id,
            label: label.to_owned(),
            enabled,
            checked: None,
            depth: 0,
        };
        self.events.push(BackendEvent::ContextMenuOpened {
            page,
            menu,
            x,
            y,
            entries: vec![
                item(STUB_BACK_COMMAND, "Back", false),
                item(STUB_RELOAD_COMMAND, "Reload", true),
                ContextMenuEntry::Separator,
                item(INSPECT_COMMAND_ID, "Inspect", true),
            ],
        });
        menu
    }

    /// Tickets of fills still waiting for their answer.
    #[must_use]
    pub fn pending_fills(&self) -> Vec<Ticket> {
        self.pending_fills
            .iter()
            .map(|(ticket, _)| *ticket)
            .collect()
    }

    /// What the stub recorded of `page`'s fills (never a value).
    #[must_use]
    pub fn fills_for_tests(&self, page: PageId) -> Value {
        self.pages
            .get(&page)
            .map_or(Value::Null, |p| Value::Array(p.fills.clone()))
    }

    /// Reports a favicon of `len` bytes declared by `document`, as the engine would, past the
    /// registry's request checks (which refuse `Stub.favicon` on a locked page).
    pub fn report_favicon(&mut self, page: PageId, document: DocumentId, len: usize) {
        let url = self
            .pages
            .get(&page)
            .and_then(|p| p.history.get(p.index).cloned())
            .unwrap_or_default();
        if let Some(png) = FaviconPng::new(vec![0x89; len]) {
            self.events.push(BackendEvent::Favicon {
                page,
                document,
                url,
                png,
            });
        }
    }

    /// Credential locks begun on `page`.
    #[must_use]
    pub fn locks_begun(&self, page: PageId) -> u64 {
        self.pages.get(&page).map_or(0, |p| p.locks_begun)
    }

    /// Dismisses an open dialog engine-side (as CEF's dialog reset does), unanswered.
    pub fn dismiss_dialog(&mut self, page: PageId, dialog: DialogId) {
        self.events
            .push(BackendEvent::DialogDismissed { page, dialog });
    }

    fn answers_json(&self) -> Value {
        self.answers
            .iter()
            .map(|answer| match answer {
                StubAnswer::Dialog {
                    page,
                    dialog,
                    accept,
                } => json!({"page": page.0, "dialog": dialog.0, "accept": accept}),
                StubAnswer::Picker {
                    page,
                    picker,
                    paths,
                } => json!({"page": page.0, "picker": picker.0, "paths": paths}),
                StubAnswer::Menu {
                    page,
                    menu,
                    command,
                } => json!({"page": page.0, "menu": menu.0, "command": command}),
            })
            .collect()
    }

    fn state(&self, page: PageId) -> Value {
        let Some(p) = self.pages.get(&page) else {
            return Value::Null;
        };
        json!({
            "url": p.history.get(p.index),
            "profile": p.profile,
            "emulation": p.emulation.keys().collect::<Vec<_>>(),
            "blob": p.blob.map(|(document, len)| json!({"document": document.0, "len": len})),
            "scripts": p.scripts.iter().map(|(document, source)| json!({
                "document": document.0,
                "len": source.len(),
            })).collect::<Vec<_>>(),
            "inputs": p.inputs,
            "visible": p.visible,
            "hidden_mode": match p.hidden_mode {
                HiddenMode::Suspend => "suspend",
                HiddenMode::KeepRunning => "keep_running",
            },
            "frame_rate": p.frame_rate,
            "navigation_origin": p.navigation_origin,
            "network": serde_json::to_value(&p.network).unwrap_or(Value::Null),
            "size": [p.size.0, p.size.1, p.size.2],
            "answered_dialogs": p.answered_dialogs,
            "answered_pickers": p.answered_pickers,
            "devtools_of": p.devtools_of.map(|parent| parent.0),
            "inspected": p.inspected.iter().map(|(x, y)| json!([x, y])).collect::<Vec<_>>(),
            "locks_begun": p.locks_begun,
            "gated": p.gated,
            "fills": p.fills,
            "edit_commands": serde_json::to_value(&p.edit_commands).unwrap_or(Value::Null),
            "frameless": p.frameless,
            "barriers": p.barriers,
            "frontend_emulation": self.frontend_emulation.contains(&page),
            "answers": self.answers_json(),
        })
    }

    fn stub_command(&mut self, page: PageId, method: &str, params: &Value) -> CdpOutcome {
        let text = |key: &str| params.get(key).and_then(Value::as_str).unwrap_or_default();
        // Oversized-payload fixtures: `repeat` repeats a text, `*_items` builds a big value here,
        // since no client may send a message that large.
        let count = |key: &str| {
            params
                .get(key)
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
        };
        let repeated = |key: &str| text(key).repeat(count("repeat").unwrap_or(1));
        match method {
            "Stub.state" => CdpOutcome::Ok {
                result: self.state(page),
            },
            "Stub.setFrameless" => {
                let frameless = params
                    .get("frameless")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                self.set_frameless(page, frameless);
                CdpOutcome::Ok { result: json!({}) }
            }
            "Stub.holdSealBarriers" => {
                self.hold_barriers = params.get("hold").and_then(Value::as_bool).unwrap_or(true);
                CdpOutcome::Ok { result: json!({}) }
            }
            "Stub.openDialog" => {
                let message = repeated("message");
                let kind = match text("kind") {
                    "confirm" => DialogKind::Confirm { message },
                    "prompt" => DialogKind::Prompt {
                        message,
                        default_text: repeated("default_text"),
                    },
                    "beforeunload" => DialogKind::BeforeUnload {
                        is_reload: params
                            .get("is_reload")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    },
                    _ => DialogKind::Alert { message },
                };
                let dialog = self.open_dialog(page, kind);
                CdpOutcome::Ok {
                    result: json!({ "dialog": dialog.0 }),
                }
            }
            "Stub.openPicker" => {
                let mode = match text("mode") {
                    "save" => PickerMode::Save,
                    "folder" => PickerMode::OpenFolder,
                    "multiple" => PickerMode::OpenMultiple,
                    _ => PickerMode::Open,
                };
                let picker = self.open_picker(page, mode);
                CdpOutcome::Ok {
                    result: json!({ "picker": picker.0 }),
                }
            }
            "Stub.console" => {
                let level = match text("level") {
                    "debug" => ConsoleLevel::Debug,
                    "warning" => ConsoleLevel::Warning,
                    "error" => ConsoleLevel::Error,
                    _ => ConsoleLevel::Info,
                };
                self.events.push(BackendEvent::Console {
                    page,
                    level,
                    message: repeated("message"),
                });
                CdpOutcome::Ok { result: json!({}) }
            }
            "Stub.emitEvent" => {
                let event_params = if let Some(n) = count("array_items") {
                    Value::Array((0..n).map(|i| json!(i)).collect())
                } else if let Some(n) = count("object_items") {
                    Value::Object((0..n).map(|i| (format!("k{i:08}"), json!(i))).collect())
                } else {
                    params.get("params").cloned().unwrap_or(Value::Null)
                };
                self.events.push(BackendEvent::CdpEvent {
                    page,
                    method: text("method").to_owned(),
                    params: event_params,
                });
                CdpOutcome::Ok { result: json!({}) }
            }
            "Stub.bigResult" => CdpOutcome::Ok {
                result: json!({ "blob": "x".repeat(count("bytes").unwrap_or(0)) }),
            },
            "Stub.dismissDialog" => {
                let dialog = DialogId(params.get("dialog").and_then(Value::as_u64).unwrap_or(0));
                self.dismiss_dialog(page, dialog);
                CdpOutcome::Ok { result: json!({}) }
            }
            "Stub.openMenu" => {
                let coordinate = |key: &str| {
                    params
                        .get(key)
                        .and_then(Value::as_f64)
                        .map_or(0.0, |v| v as f32)
                };
                let menu = self.open_menu(page, coordinate("x"), coordinate("y"));
                CdpOutcome::Ok {
                    result: json!({ "menu": menu.0 }),
                }
            }
            "Stub.dismissMenu" => {
                let menu = MenuId(params.get("menu").and_then(Value::as_u64).unwrap_or(0));
                self.events
                    .push(BackendEvent::ContextMenuDismissed { page, menu });
                CdpOutcome::Ok { result: json!({}) }
            }
            "Stub.frontendEmulation" => {
                self.frontend_emulation.insert(page);
                CdpOutcome::Ok { result: json!({}) }
            }
            "Stub.cursor" => {
                let cursor = serde_json::from_value::<Cursor>(
                    params.get("cursor").cloned().unwrap_or(Value::Null),
                )
                .unwrap_or_default();
                self.events
                    .push(BackendEvent::CursorChanged { page, cursor });
                CdpOutcome::Ok { result: json!({}) }
            }
            "Stub.toolbar" => {
                let header = |key: &str| params.get(key).and_then(Value::as_str).map(str::to_owned);
                self.events
                    .push(BackendEvent::ToolbarResponse(ToolbarResponse {
                        page,
                        document: params
                            .get("document")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        method: text("method").to_owned(),
                        url: text("url").to_owned(),
                        full: header("full"),
                        summary: header("summary"),
                    }));
                CdpOutcome::Ok { result: json!({}) }
            }
            "Stub.loadError" => {
                self.events.push(BackendEvent::Load(LoadEvent::Error {
                    page,
                    url: text("url").to_owned(),
                    code: params
                        .get("code")
                        .and_then(Value::as_i64)
                        .and_then(|code| i32::try_from(code).ok())
                        .unwrap_or(-2),
                    text: text("text").to_owned(),
                    main_frame: params
                        .get("main_frame")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                }));
                CdpOutcome::Ok { result: json!({}) }
            }
            "Stub.favicon" => {
                let len = params
                    .get("len")
                    .and_then(Value::as_u64)
                    .and_then(|len| usize::try_from(len).ok())
                    .unwrap_or(0);
                let document = DocumentId(
                    params
                        .get("document")
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                );
                let url = self
                    .pages
                    .get(&page)
                    .and_then(|p| p.history.get(p.index).cloned())
                    .unwrap_or_default();
                // The host never forwards an empty or oversized icon.
                match FaviconPng::new(vec![0x89; len]) {
                    Some(png) => {
                        self.events.push(BackendEvent::Favicon {
                            page,
                            document,
                            url,
                            png,
                        });
                        CdpOutcome::Ok {
                            result: json!({"emitted": true}),
                        }
                    }
                    None => CdpOutcome::Ok {
                        result: json!({"emitted": false}),
                    },
                }
            }
            "Stub.crash" => {
                self.events.push(BackendEvent::Crashed {
                    page,
                    status: Some(RendererTermination::Crashed),
                });
                CdpOutcome::Ok { result: json!({}) }
            }
            _ => CdpOutcome::Error {
                code: -32601,
                message: format!("'{method}' wasn't found"),
            },
        }
    }
}

impl PageBackend for StubBackend {
    fn create_page(&mut self, page: PageId, spec: PageSpec<'_>) -> Result<(), BackendError> {
        let profile = match spec.profile {
            conn_web_proto::ProfileSelector::Shared => "shared".to_owned(),
            conn_web_proto::ProfileSelector::Persistent { name } => format!("persistent:{name}"),
            conn_web_proto::ProfileSelector::Ephemeral => format!("ephemeral:{}", page.0),
        };
        self.pages.insert(
            page,
            StubPage {
                history: vec![spec.url.to_owned()],
                profile,
                visible: true,
                frame_rate: 60,
                network: spec.policy.network.clone(),
                size: (spec.width, spec.height, spec.scale_milli),
                ..StubPage::default()
            },
        );
        self.initial.push(page);
        Ok(())
    }

    fn close_page(&mut self, page: PageId, _reason: CloseReason) {
        self.pages.remove(&page);
    }

    fn navigate(&mut self, page: PageId, url: &str) -> Result<(), BackendError> {
        let p = self.pages.get_mut(&page).ok_or_else(|| missing(page))?;
        p.history.truncate(p.index + 1);
        p.history.push(url.to_owned());
        p.index = p.history.len() - 1;
        self.events.push(BackendEvent::LoadingChanged {
            page,
            loading: LoadingState::Loading { progress: 0.1 },
        });
        self.commit(page);
        Ok(())
    }

    fn history(&mut self, page: PageId, delta: i32) -> Result<(), BackendError> {
        let p = self.pages.get_mut(&page).ok_or_else(|| missing(page))?;
        let target = i64::try_from(p.index).unwrap_or(0) + i64::from(delta);
        let target = usize::try_from(target)
            .ok()
            .filter(|t| *t < p.history.len())
            .ok_or_else(|| BackendError("no such history entry".into()))?;
        p.index = target;
        self.commit(page);
        Ok(())
    }

    fn set_policy(&mut self, page: PageId, policy: &PagePolicy) -> Result<(), BackendError> {
        let p = self.pages.get_mut(&page).ok_or_else(|| missing(page))?;
        p.network.clone_from(&policy.network);
        Ok(())
    }

    fn edit_command(&mut self, page: PageId, command: EditCommand) -> Result<(), BackendError> {
        let p = self.pages.get_mut(&page).ok_or_else(|| missing(page))?;
        if p.frameless {
            return Err(BackendError(
                "the view has no frame to run the command in".into(),
            ));
        }
        p.edit_commands.push(command);
        p.unfenced += 1;
        Ok(())
    }

    fn input(&mut self, page: PageId, _event: &InputEvent) -> Result<(), BackendError> {
        let p = self.pages.get_mut(&page).ok_or_else(|| missing(page))?;
        p.inputs += 1;
        p.unfenced += 1;
        Ok(())
    }

    fn resize(
        &mut self,
        page: PageId,
        width: u32,
        height: u32,
        scale_milli: u32,
    ) -> Result<(), BackendError> {
        let p = self.pages.get_mut(&page).ok_or_else(|| missing(page))?;
        p.size = (width, height, scale_milli);
        Ok(())
    }

    fn set_visible(
        &mut self,
        page: PageId,
        visible: bool,
        mode: HiddenMode,
    ) -> Result<(), BackendError> {
        let p = self.pages.get_mut(&page).ok_or_else(|| missing(page))?;
        p.hidden_mode = mode;
        p.visible = visible;
        Ok(())
    }

    fn set_frame_rate(&mut self, page: PageId, frames_per_second: u32) -> Result<(), BackendError> {
        let p = self.pages.get_mut(&page).ok_or_else(|| missing(page))?;
        p.frame_rate = frames_per_second;
        Ok(())
    }

    fn set_navigation_origin(
        &mut self,
        page: PageId,
        origin: Option<&str>,
    ) -> Result<(), BackendError> {
        let p = self.pages.get_mut(&page).ok_or_else(|| missing(page))?;
        p.navigation_origin = origin.map(str::to_owned);
        Ok(())
    }

    fn open_devtools(
        &mut self,
        parent: PageId,
        devtools: PageId,
        width: u32,
        height: u32,
        scale_milli: u32,
    ) -> Result<(), BackendError> {
        let profile = self
            .pages
            .get(&parent)
            .ok_or_else(|| missing(parent))?
            .profile
            .clone();
        self.pages.insert(
            devtools,
            StubPage {
                history: vec![conn_web::host_page::DEVTOOLS_FRONTEND_URL.to_owned()],
                profile,
                visible: true,
                frame_rate: 60,
                size: (width, height, scale_milli),
                devtools_of: Some(parent),
                ..StubPage::default()
            },
        );
        Ok(())
    }

    fn inspect(&mut self, parent: PageId, x: f32, y: f32) {
        if let Some(p) = self.pages.get_mut(&parent) {
            p.inspected.push((x, y));
        }
    }

    fn devtools_emulation(&self, page: PageId) -> bool {
        self.frontend_emulation.contains(&page)
    }

    fn answer_context_menu(&mut self, page: PageId, menu: MenuId, command: Option<i32>) {
        self.answers.push(StubAnswer::Menu {
            page,
            menu,
            command,
        });
    }

    fn execute_js(
        &mut self,
        _ticket: Ticket,
        page: PageId,
        document: DocumentId,
        _origin: &str,
        _world: &ScriptWorld,
        source: &str,
        _timeout_ms: u32,
    ) -> Option<JsOutcome> {
        if !self.pages.contains_key(&page) {
            return Some(JsOutcome::DocumentChanged { current: None });
        }
        // An oversized-result fixture: `stub:big:<bytes>` returns a string of that many bytes.
        if let Some(bytes) = source
            .strip_prefix("stub:big:")
            .and_then(|n| n.parse::<usize>().ok())
        {
            return Some(JsOutcome::Value {
                json: Value::String("j".repeat(bytes)).to_string(),
            });
        }
        Some(JsOutcome::Value {
            json: json!({ "document": document.0, "source_len": source.len() }).to_string(),
        })
    }

    fn cdp(
        &mut self,
        _ticket: Ticket,
        page: PageId,
        method: &str,
        params: &Value,
    ) -> Option<CdpOutcome> {
        if method.starts_with("Stub.") {
            return Some(self.stub_command(page, method, params));
        }
        let Some(p) = self.pages.get_mut(&page) else {
            return Some(CdpOutcome::Error {
                code: -32000,
                message: "no page".into(),
            });
        };
        if let Some(name) = method.strip_prefix("Emulation.set") {
            p.emulation.insert(name.to_owned(), params.clone());
        } else if let Some(name) = method.strip_prefix("Emulation.clear") {
            p.emulation.remove(name);
        }
        Some(CdpOutcome::Ok { result: json!({}) })
    }

    fn reset_emulation(&mut self, page: PageId) {
        self.frontend_emulation.remove(&page);
        if let Some(p) = self.pages.get_mut(&page) {
            p.emulation.clear();
        }
    }

    fn set_document_blob(&mut self, page: PageId, document: DocumentId, blob: Option<&OpaqueBlob>) {
        if let Some(p) = self.pages.get_mut(&page) {
            p.blob = blob.map(|b| (document, b.0.len()));
        }
    }

    fn arm_document(
        &mut self,
        page: PageId,
        document: DocumentId,
        scripts: &[ArmedScript],
    ) -> Result<(), BackendError> {
        let p = self.pages.get_mut(&page).ok_or_else(|| missing(page))?;
        p.armed = Some((document, scripts.to_vec()));
        Ok(())
    }

    fn bind_document(&mut self, _page: PageId, _commit: u64, _document: DocumentId) {}

    fn answer_dialog(&mut self, page: PageId, dialog: DialogId, accept: bool, _text: Option<&str>) {
        self.answers.push(StubAnswer::Dialog {
            page,
            dialog,
            accept,
        });
        if let Some(p) = self.pages.get_mut(&page) {
            p.answered_dialogs.push((dialog.0, accept));
        }
    }

    fn answer_picker(&mut self, page: PageId, picker: PickerId, paths: &[String]) {
        self.answers.push(StubAnswer::Picker {
            page,
            picker,
            paths: paths.len(),
        });
        if let Some(p) = self.pages.get_mut(&page) {
            p.answered_pickers.push((picker.0, paths.len()));
        }
    }

    fn has_new_frame(&mut self, page: PageId) -> bool {
        self.pages.get(&page).is_some_and(|p| p.visible)
    }

    fn paint(&mut self, _page: PageId, frame_no: u64, _width: u32, _height: u32, bgra: &mut [u8]) {
        if let Some((stamp, body)) = bgra.split_first_chunk_mut::<8>() {
            *stamp = frame_no.to_le_bytes();
            body.fill(fill_byte(frame_no));
        }
    }

    fn poll_events(&mut self) -> Vec<BackendEvent> {
        for page in std::mem::take(&mut self.initial) {
            self.commit(page);
        }
        if !self.hold_locks {
            for (page, ticket) in std::mem::take(&mut self.pending_locks) {
                self.events.push(BackendEvent::CredentialLockReady {
                    page,
                    ticket,
                    sealed: !self.fail_locks,
                });
            }
        }
        let now = Instant::now();
        let answer = self.fill_answer.unwrap_or(FillReport::Filled);
        let hold = self.hold_fills;
        let mut kept = Vec::new();
        for (ticket, deadline) in std::mem::take(&mut self.pending_fills) {
            let report = if !hold {
                Some(answer)
            } else if deadline <= now {
                Some(FillReport::TimedOut)
            } else {
                None
            };
            match report {
                Some(report) => self
                    .events
                    .push(BackendEvent::FillCompleted { ticket, report }),
                None => kept.push((ticket, deadline)),
            }
        }
        self.pending_fills = kept;
        let mut kept = Vec::new();
        for (ticket, deadline) in std::mem::take(&mut self.pending_barriers) {
            let outcome = if self.fail_barriers {
                Some(Err("the stub fails input barriers".to_owned()))
            } else if !self.hold_barriers {
                Some(Ok(()))
            } else if deadline <= now {
                Some(Err("the input barrier timed out".to_owned()))
            } else {
                None
            };
            match outcome {
                Some(outcome) => self
                    .events
                    .push(BackendEvent::SealBarrierDone { ticket, outcome }),
                None => kept.push((ticket, deadline)),
            }
        }
        self.pending_barriers = kept;
        std::mem::take(&mut self.events)
    }

    fn begin_credential_lock(&mut self, page: PageId, _document: DocumentId, ticket: Ticket) {
        if let Some(p) = self.pages.get_mut(&page) {
            p.locks_begun += 1;
            p.gated = true;
        }
        self.pending_locks.push((page, ticket));
    }

    fn end_credential_lock(&mut self, page: PageId) {
        if let Some(p) = self.pages.get_mut(&page) {
            p.gated = false;
        }
    }

    fn fill_credential(
        &mut self,
        ticket: Ticket,
        spec: FillSpec<'_>,
        timeout: Duration,
    ) -> Option<FillReport> {
        let Some(p) = self.pages.get_mut(&spec.page) else {
            return Some(FillReport::DocumentChanged);
        };
        p.fills.push(json!({
            "document": spec.document.0,
            "field": spec.field,
            "target": match spec.target {
                conn_web_proto::CredentialTarget::Selector(_) => "selector",
                conn_web_proto::CredentialTarget::Auto { .. } => "auto",
            },
            "lock": spec.lock,
            "value_len": spec.value.expose().len(),
        }));
        self.pending_fills.push((ticket, Instant::now() + timeout));
        None
    }

    fn seal_barrier(
        &mut self,
        ticket: Ticket,
        page: PageId,
        timeout: Duration,
    ) -> Option<Result<(), BackendError>> {
        let Some(p) = self.pages.get_mut(&page) else {
            return Some(Err(missing(page)));
        };
        // Every input since the last barrier is fenced; the answer comes at the next poll, as
        // a renderer's fence answer would.
        p.barriers.push(std::mem::take(&mut p.unfenced));
        self.pending_barriers
            .push((ticket, Instant::now() + timeout));
        None
    }
}
