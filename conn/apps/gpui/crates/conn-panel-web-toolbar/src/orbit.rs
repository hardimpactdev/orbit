//! The Orbit tool of the bar (`apps/web/src/laravelToolbar/ui/orbit.tsx`, `dependencies.tsx`,
//! `useOrbit.ts`): the Instance behind the page, seen through the Orbit Gateway. The calls and
//! their rules (shared Gateway client and allowlist, authorized environment, own-Instance write
//! guard) live in `conn_web_toolbar::orbit`.
//!
//! Nothing here reaches Hub on its own. Navigation and captured responses only note the page's
//! domain, and the bar shows an idle Orbit entry for it. The lookup runs when the user asks for
//! Orbit controls, and each tab reads its own data when it opens: Processes, Logs, and the
//! dependency tabs. Polling runs only while a polling tab is visible.
//!
//! Every reply carries the request generation it was asked under. A new domain, a new
//! environment or a new lookup starts a new generation, so a late reply of an earlier one, even
//! for the same domain (`A -> B -> A`), is dropped.
//!
//! The application log is a tail read every few seconds: Orbit's log stream is a Pusher channel
//! the Gateway leases per call, and `conn-orbit`'s realtime follower covers the Tasks channel
//! only, so the live stream is not ported.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use conn_theme::Tokens;
use conn_web_toolbar::layout::{SortValue, next_table_sort, sort_table_rows};
use conn_web_toolbar::model::format_bytes;
use conn_web_toolbar::orbit::{
    LogLine, OrbitDependencies, OrbitPage, OrbitProcess, OrbitRefusal, OrbitToolClient,
    ProcessAction, ProcessStatus, has_process_warning, parse_log_lines, split_log_levels,
};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::h_flex;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, ClickEvent, ClipboardItem, Context, FontWeight, IntoElement, ScrollHandle,
    SharedString, Window, div, px,
};

use super::parts::{
    self, Align, MONO, SMALL_PX, TEXT_PX, Tone, Value as Cell, Width, body_row, cell, empty_row,
    head_row, key_value_rows, sort_header, stat, stat_strip, underline_tabs,
};
use super::{PanelId, WebToolbar};
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome;
use conn_ui::color::to_hsla;
use conn_ui::theme::hsla_alpha;

const LOG_LINES: u32 = 200;
const PROCESS_REFRESH: Duration = Duration::from_secs(5);
const LOG_REFRESH: Duration = Duration::from_secs(3);

/// The Orbit panel's tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OrbitTab {
    Instance,
    Processes,
    Logs,
    Composer,
    Javascript,
}

impl OrbitTab {
    /// Tabs whose data changes behind our back and is read again on a timer while visible.
    const fn polls(self) -> bool {
        matches!(self, Self::Processes | Self::Logs)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OrbitState {
    /// An eligible page: the entry shows, and nothing has been asked yet.
    Idle,
    /// The user asked: the authorized environment and the page's Instance are being matched.
    Loading,
    /// No controls for this page; page diagnostics stay as they are.
    Refused(OrbitRefusal),
    /// The page is the thread's authorized environment's Instance.
    Ready {
        page: OrbitPage,
        error: Option<String>,
    },
}

/// One tab's data: read only once the tab opens.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Load<T> {
    Idle,
    Loading,
    Ready(T),
    Failed(String),
}

impl<T> Load<T> {
    const fn wants_read(&self) -> bool {
        matches!(self, Self::Idle | Self::Failed(_))
    }
}

#[derive(Clone, Debug, PartialEq)]
enum ProcessLog {
    Reading,
    Ready(String),
    Failed(String),
}

/// The application log of the Instance.
#[derive(Clone, Debug, Default, PartialEq)]
struct AppLog {
    text: String,
    refreshing: bool,
    error: Option<String>,
}

/// What the bar knows about the page's Orbit Instance.
pub struct OrbitTool {
    client: Option<OrbitToolClient>,
    /// Tests: any use of the Gateway client panics (see [`OrbitTool::panic_on_gateway_for_test`]).
    #[cfg(test)]
    gateway_tripwire: bool,
    /// Tests: each Gateway use the tool asked for, in order.
    #[cfg(test)]
    pub(crate) calls_for_test: Vec<&'static str>,
    /// The page's domain, when Orbit could serve it: the entry shows for it.
    domain: Option<String>,
    /// The thread's Orbit environment: only its Instance gets controls.
    environment: Option<String>,
    /// Bumped by every new domain, environment and lookup: replies of another one are dropped.
    generation: u64,
    pub(crate) state: OrbitState,
    processes: Load<Vec<OrbitProcess>>,
    deps: Load<OrbitDependencies>,
    pub(crate) tab: OrbitTab,
    selected: Option<i64>,
    follow_process: bool,
    follow_app: bool,
    busy: HashSet<i64>,
    process_log: (Option<i64>, ProcessLog),
    app_log: AppLog,
    process_scroll: ScrollHandle,
    app_scroll: ScrollHandle,
    last_processes: Option<Instant>,
    last_process_log: Option<Instant>,
    last_app_log: Option<Instant>,
    reading_processes: bool,
    reading_process_log: bool,
    reading_app_log: bool,
    /// The generation a polling loop runs for, while one runs.
    polling: Option<u64>,
    pub(crate) deps_sort: Option<conn_web_toolbar::layout::TableSort>,
}

impl std::fmt::Debug for OrbitTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitTool")
            .field("domain", &self.domain)
            .field("environment", &self.environment)
            .field("generation", &self.generation)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl OrbitTool {
    pub(super) fn new(_cx: &mut Context<'_, WebToolbar>) -> Self {
        Self {
            client: OrbitToolClient::new().ok(),
            #[cfg(test)]
            gateway_tripwire: false,
            #[cfg(test)]
            calls_for_test: Vec::new(),
            domain: None,
            environment: None,
            generation: 0,
            state: OrbitState::Idle,
            processes: Load::Idle,
            deps: Load::Idle,
            tab: OrbitTab::Instance,
            selected: None,
            follow_process: true,
            follow_app: true,
            busy: HashSet::new(),
            process_log: (None, ProcessLog::Reading),
            app_log: AppLog::default(),
            process_scroll: ScrollHandle::new(),
            app_scroll: ScrollHandle::new(),
            last_processes: None,
            last_process_log: None,
            last_app_log: None,
            reading_processes: false,
            reading_process_log: false,
            reading_app_log: false,
            polling: None,
            deps_sort: None,
        }
    }

    /// Tests never reach the Gateway: the scheduler of a test cannot wait on Tokio. Uses are
    /// still recorded in `calls_for_test`.
    #[cfg(test)]
    pub(super) fn offline_for_test(&mut self) {
        self.client = None;
    }

    /// Tests: a Gateway client that panics on any use, the fake behind "diagnostics make no
    /// Gateway call". Every call the tool makes takes its client from [`Self::gateway`].
    #[cfg(test)]
    pub(super) fn panic_on_gateway_for_test(&mut self) {
        self.client = OrbitToolClient::new().ok();
        assert!(self.client.is_some(), "the fake needs a client to guard");
        self.gateway_tripwire = true;
    }

    /// The Gateway client, for the call `what` about to be made.
    fn gateway(&mut self, what: &'static str) -> Option<OrbitToolClient> {
        #[cfg(test)]
        {
            assert!(
                !self.gateway_tripwire,
                "the toolbar reached the Orbit Gateway (OrbitToolClient): {what}"
            );
            self.calls_for_test.push(what);
        }
        let _ = what;
        self.client.clone()
    }

    #[cfg(test)]
    pub(super) fn set_dependencies_for_test(&mut self, data: OrbitDependencies) {
        self.deps = Load::Ready(data);
    }

    #[cfg(test)]
    pub(super) fn set_processes_for_test(&mut self, processes: Vec<OrbitProcess>) {
        self.processes = Load::Ready(processes);
    }

    #[cfg(test)]
    pub(super) fn generation_for_test(&self) -> u64 {
        self.generation
    }

    /// Forgets everything of the previous domain, environment or lookup, and starts a new
    /// generation so its late replies are dropped.
    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.state = OrbitState::Idle;
        self.processes = Load::Idle;
        self.deps = Load::Idle;
        self.selected = None;
        self.busy.clear();
        self.process_log = (None, ProcessLog::Reading);
        self.app_log = AppLog::default();
        self.last_processes = None;
        self.last_process_log = None;
        self.last_app_log = None;
        self.reading_processes = false;
        self.reading_process_log = false;
        self.reading_app_log = false;
        self.polling = None;
    }

    /// The bar shows the idle Orbit entry for any page Orbit could serve.
    pub(super) fn is_eligible(&self) -> bool {
        self.domain.is_some()
    }

    /// Controls are loaded for the page.
    pub(super) fn is_ready(&self) -> bool {
        matches!(self.state, OrbitState::Ready { .. })
    }

    pub(super) fn has_warnings(&self) -> bool {
        self.is_ready() && has_process_warning(self.processes())
    }

    fn page(&self) -> Option<&OrbitPage> {
        match &self.state {
            OrbitState::Ready { page, .. } => Some(page),
            _ => None,
        }
    }

    /// Whether a reply asked under `generation` for `instance` is still the current one.
    fn is_current(&self, generation: u64, instance: i64) -> bool {
        self.generation == generation && self.page().is_some_and(|p| p.instance_id == instance)
    }

    fn processes(&self) -> &[OrbitProcess] {
        match &self.processes {
            Load::Ready(processes) => processes,
            _ => &[],
        }
    }

    fn selected_process(&self) -> Option<&OrbitProcess> {
        let processes = self.processes();
        processes
            .iter()
            .find(|p| Some(p.id) == self.selected)
            .or_else(|| processes.first())
    }
}

pub(super) fn orbit_icon(tokens: &Tokens) -> AnyElement {
    gpui_kit::svg()
        .path("brand/orbit.svg")
        .size(px(14.0))
        .flex_none()
        .text_color(to_hsla(tokens.muted_foreground))
        .into_any_element()
}

/// The host of a page URL, when it is a name Orbit could serve.
fn page_domain(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    // Orbit serves dotted names; an address or `localhost` is never an Instance's domain.
    (host.parse::<std::net::IpAddr>().is_err() && conn_web_toolbar::orbit::valid_domain(&host))
        .then_some(host)
}

impl WebToolbar {
    /// The Conn server this thread runs on: only the Instance behind its Orbit environment gets
    /// controls. Nothing is asked here; the environment is matched when the user loads controls.
    pub fn set_environment(&mut self, environment_id: String, cx: &mut Context<'_, Self>) {
        let environment = Some(environment_id).filter(|id| !id.is_empty());
        if self.orbit.environment == environment {
            return;
        }
        self.orbit.environment = environment;
        self.orbit.reset();
        cx.notify();
    }

    /// The page moved to `url`: a new domain clears the old controls. No request is made.
    pub(super) fn orbit_page_changed(&mut self, url: &str, cx: &mut Context<'_, Self>) {
        let domain = page_domain(url);
        if self.orbit.domain == domain {
            return;
        }
        self.orbit.domain = domain;
        self.orbit.reset();
        cx.notify();
    }

    /// The user asked for Orbit controls: match the page's Instance to the thread's authorized
    /// environment. Without a bound environment nothing is sent.
    pub(crate) fn load_orbit_controls(&mut self, cx: &mut Context<'_, Self>) {
        let Some(domain) = self.orbit.domain.clone() else {
            return;
        };
        if matches!(
            self.orbit.state,
            OrbitState::Loading | OrbitState::Ready { .. }
        ) {
            return;
        }
        self.orbit.reset();
        let generation = self.orbit.generation;
        let Some(environment) = self.orbit.environment.clone() else {
            self.orbit.state = OrbitState::Refused(OrbitRefusal::NoEnvironment);
            cx.notify();
            return;
        };
        self.orbit.state = OrbitState::Loading;
        cx.notify();
        let Some(client) = self.orbit.gateway("resolve") else {
            // Offline tests answer through `apply_orbit_authorization` themselves.
            if !cfg!(test) {
                self.orbit.state = OrbitState::Refused(OrbitRefusal::Unavailable(
                    "the Orbit Gateway client could not start.".to_owned(),
                ));
            }
            return;
        };
        let task = conn_ui::RT.spawn(async move {
            client
                .authorize_page(&domain, Some(environment.as_str()))
                .await
        });
        cx.spawn(async move |this, cx| {
            let result = task
                .await
                .unwrap_or_else(|error| Err(OrbitRefusal::Unavailable(error.to_string())));
            let _ = this.update(cx, |this, cx| {
                this.apply_orbit_authorization(generation, result, cx);
            });
        })
        .detach();
    }

    /// The lookup's answer, if it is still the current generation's.
    pub(crate) fn apply_orbit_authorization(
        &mut self,
        generation: u64,
        result: Result<OrbitPage, OrbitRefusal>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.orbit.generation != generation
            || !matches!(self.orbit.state, OrbitState::Loading)
            || result
                .as_ref()
                .is_ok_and(|page| self.orbit.domain.as_deref() != Some(page.domain.as_str()))
        {
            return;
        }
        self.orbit.state = match result {
            Ok(page) => OrbitState::Ready { page, error: None },
            Err(refusal) => OrbitState::Refused(refusal),
        };
        if self.active() == Some(PanelId::Orbit) {
            self.load_orbit_tab(cx);
        }
        cx.notify();
    }

    /// The user picked `tab`: it reads its own data now, and only it.
    pub(crate) fn open_orbit_tab(&mut self, tab: OrbitTab, cx: &mut Context<'_, Self>) {
        self.orbit.tab = tab;
        self.orbit.last_process_log = None;
        self.orbit.last_app_log = None;
        self.load_orbit_tab(cx);
        cx.notify();
    }

    /// Reads what the visible tab needs and has not read yet, and polls a polling tab.
    fn load_orbit_tab(&mut self, cx: &mut Context<'_, Self>) {
        if !self.orbit.is_ready() {
            return;
        }
        match self.orbit.tab {
            OrbitTab::Instance => {}
            OrbitTab::Processes => {
                if self.orbit.processes.wants_read() {
                    self.refresh_processes(cx);
                } else {
                    self.read_process_log(cx);
                }
            }
            OrbitTab::Logs => self.read_app_log(cx),
            OrbitTab::Composer | OrbitTab::Javascript => {
                if self.orbit.deps.wants_read() {
                    self.load_dependencies(cx);
                }
            }
        }
        self.ensure_orbit_polling(cx);
    }

    fn load_dependencies(&mut self, cx: &mut Context<'_, Self>) {
        let Some(instance_id) = self.orbit.page().map(|p| p.instance_id) else {
            return;
        };
        let generation = self.orbit.generation;
        self.orbit.deps = Load::Loading;
        let Some(client) = self.orbit.gateway("dependencies") else {
            return;
        };
        let task = conn_ui::RT.spawn(async move { client.dependencies(instance_id).await });
        cx.spawn(async move |this, cx| {
            let result = match task.await {
                Ok(Ok(data)) => Ok(data),
                Ok(Err(error)) => Err(error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                this.apply_dependencies(generation, instance_id, result, cx);
            });
        })
        .detach();
    }

    pub(crate) fn apply_dependencies(
        &mut self,
        generation: u64,
        instance_id: i64,
        result: Result<OrbitDependencies, String>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.orbit.is_current(generation, instance_id) {
            return;
        }
        self.orbit.deps = match result {
            Ok(data) => Load::Ready(data),
            Err(error) => Load::Failed(error),
        };
        cx.notify();
    }

    /// Whether the visible panel shows a tab that is read again on a timer.
    pub(crate) fn orbit_should_poll(&self) -> bool {
        self.active() == Some(PanelId::Orbit) && self.orbit.is_ready() && self.orbit.tab.polls()
    }

    /// Process states change behind our back (crashes, other clients): while a polling tab is
    /// visible, its data is read again on a timer. The loop ends once the tab is hidden or the
    /// generation changes; opening the tab again starts a new one.
    fn ensure_orbit_polling(&mut self, cx: &mut Context<'_, Self>) {
        let generation = self.orbit.generation;
        if self.orbit.polling == Some(generation) || !self.orbit_should_poll() {
            return;
        }
        self.orbit.polling = Some(generation);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let alive = this.update(cx, |this, cx| this.orbit_tick(generation, cx));
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// One polling step; `false` ends the loop.
    pub(crate) fn orbit_tick(&mut self, generation: u64, cx: &mut Context<'_, Self>) -> bool {
        if self.orbit.polling != Some(generation) {
            return false;
        }
        if self.orbit.generation != generation || !self.orbit_should_poll() {
            self.orbit.polling = None;
            return false;
        }
        let due =
            |last: Option<Instant>, every: Duration| last.is_none_or(|at| at.elapsed() >= every);
        match self.orbit.tab {
            OrbitTab::Processes => {
                if due(self.orbit.last_processes, PROCESS_REFRESH) {
                    self.refresh_processes(cx);
                }
                let selected_up = self
                    .orbit
                    .selected_process()
                    .is_some_and(|p| p.status.may_be_up());
                let following = self.orbit.follow_process && selected_up;
                let every = if following {
                    LOG_REFRESH
                } else {
                    Duration::from_secs(3600)
                };
                let wrong_process =
                    self.orbit.selected_process().map(|p| p.id) != self.orbit.process_log.0;
                if wrong_process || (following && due(self.orbit.last_process_log, every)) {
                    self.read_process_log(cx);
                }
            }
            OrbitTab::Logs
                if self.orbit.follow_app && due(self.orbit.last_app_log, LOG_REFRESH) =>
            {
                self.read_app_log(cx);
            }
            _ => {}
        }
        true
    }

    pub(crate) fn refresh_processes(&mut self, cx: &mut Context<'_, Self>) {
        let Some(instance_id) = self.orbit.page().map(|p| p.instance_id) else {
            return;
        };
        if self.orbit.reading_processes {
            return;
        }
        let generation = self.orbit.generation;
        self.orbit.last_processes = Some(Instant::now());
        if self.orbit.processes.wants_read() {
            self.orbit.processes = Load::Loading;
        }
        let Some(client) = self.orbit.gateway("processes") else {
            return;
        };
        self.orbit.reading_processes = true;
        let task = conn_ui::RT.spawn(async move { client.processes(instance_id).await });
        cx.spawn(async move |this, cx| {
            let result = match task.await {
                Ok(Ok(list)) => Ok(list),
                Ok(Err(error)) => Err(error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                this.apply_processes(generation, instance_id, result, cx);
            });
        })
        .detach();
    }

    /// A process list: a failed refresh keeps the list already shown.
    pub(crate) fn apply_processes(
        &mut self,
        generation: u64,
        instance_id: i64,
        result: Result<Vec<OrbitProcess>, String>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.orbit.is_current(generation, instance_id) {
            return;
        }
        self.orbit.reading_processes = false;
        match result {
            Ok(list) => self.orbit.processes = Load::Ready(list),
            Err(error) if !matches!(self.orbit.processes, Load::Ready(_)) => {
                self.orbit.processes = Load::Failed(error);
            }
            Err(_) => {}
        }
        if self.orbit.tab == OrbitTab::Processes
            && self.orbit.selected_process().map(|p| p.id) != self.orbit.process_log.0
        {
            self.read_process_log(cx);
        }
        cx.notify();
    }

    /// The selected process's log: read again every few seconds while following, and on retry.
    /// A read that fails keeps the last tail while following, and ends in an error with Retry
    /// otherwise.
    pub(crate) fn read_process_log(&mut self, cx: &mut Context<'_, Self>) {
        let Some(instance_id) = self.orbit.page().map(|p| p.instance_id) else {
            return;
        };
        let Some(process) = self.orbit.selected_process().cloned() else {
            return;
        };
        if self.orbit.reading_process_log {
            return;
        }
        let generation = self.orbit.generation;
        self.orbit.last_process_log = Some(Instant::now());
        if self.orbit.process_log.0 != Some(process.id) {
            self.orbit.process_log = (Some(process.id), ProcessLog::Reading);
            cx.notify();
        }
        let Some(client) = self.orbit.gateway("process-log") else {
            return;
        };
        self.orbit.reading_process_log = true;
        let id = process.id;
        let task = conn_ui::RT.spawn(async move {
            tokio::time::timeout(Duration::from_secs(35), client.process_logs(id, LOG_LINES)).await
        });
        cx.spawn(async move |this, cx| {
            let result: Result<String, String> = match task.await {
                Ok(Ok(Ok(text))) => Ok(text),
                Ok(Ok(Err(error))) => Err(error.to_string()),
                Ok(Err(_)) => Err("Orbit did not return the log in time.".to_owned()),
                Err(error) => Err(error.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                this.apply_process_log(generation, instance_id, id, result, cx);
            });
        })
        .detach();
    }

    /// A process log tail, kept only for the generation, Instance and process it was read for.
    pub(crate) fn apply_process_log(
        &mut self,
        generation: u64,
        instance_id: i64,
        process_id: i64,
        result: Result<String, String>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.orbit.is_current(generation, instance_id) {
            return;
        }
        self.orbit.reading_process_log = false;
        if self.orbit.selected_process().map(|p| p.id) != Some(process_id) {
            return;
        }
        let keep_tail = self.orbit.follow_process
            && matches!(&self.orbit.process_log, (Some(p), ProcessLog::Ready(_)) if *p == process_id);
        self.orbit.process_log = match result {
            Ok(text) => (Some(process_id), ProcessLog::Ready(text)),
            Err(_) if keep_tail => self.orbit.process_log.clone(),
            Err(error) => (Some(process_id), ProcessLog::Failed(error)),
        };
        if self.orbit.follow_process {
            self.orbit.process_scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    fn read_app_log(&mut self, cx: &mut Context<'_, Self>) {
        let Some(instance_id) = self.orbit.page().map(|p| p.instance_id) else {
            return;
        };
        if self.orbit.reading_app_log {
            return;
        }
        let generation = self.orbit.generation;
        self.orbit.last_app_log = Some(Instant::now());
        let Some(client) = self.orbit.gateway("app-log") else {
            return;
        };
        self.orbit.reading_app_log = true;
        let task =
            conn_ui::RT.spawn(async move { client.instance_logs(instance_id, LOG_LINES).await });
        cx.spawn(async move |this, cx| {
            let result = match task.await {
                Ok(Ok(text)) => Ok(text),
                Ok(Err(error)) => Err(error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                this.apply_app_log(generation, instance_id, result, cx);
            });
        })
        .detach();
    }

    /// An application log tail, kept only for the generation and Instance it was read for.
    pub(crate) fn apply_app_log(
        &mut self,
        generation: u64,
        instance_id: i64,
        result: Result<String, String>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.orbit.is_current(generation, instance_id) {
            return;
        }
        self.orbit.reading_app_log = false;
        match result {
            Ok(text) => {
                self.orbit.app_log = AppLog {
                    text,
                    refreshing: true,
                    error: None,
                };
            }
            Err(error) => {
                self.orbit.app_log.refreshing = true;
                self.orbit.app_log.error = Some(error);
            }
        }
        if self.orbit.follow_app {
            self.orbit.app_scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    /// Starts, stops or restarts processes of the thread's own Instance: the page's Instance
    /// once it matched the authorized environment. Each write reads that Instance's process list
    /// again first and is refused for a process outside it.
    fn run_process_action(
        &mut self,
        targets: Vec<OrbitProcess>,
        action: ProcessAction,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(instance_id) = self.orbit.page().map(|p| p.instance_id) else {
            return;
        };
        let generation = self.orbit.generation;
        if let OrbitState::Ready { error, .. } = &mut self.orbit.state {
            *error = None;
        }
        for process in targets {
            let Some(client) = self.orbit.gateway("process-action") else {
                continue;
            };
            self.orbit.busy.insert(process.id);
            let id = process.id;
            let task = conn_ui::RT
                .spawn(async move { client.act(instance_id, Some(instance_id), id, action).await });
            cx.spawn(async move |this, cx| {
                let result = match task.await {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(error) => Err(error.to_string()),
                };
                let _ = this.update(cx, |this, cx| {
                    this.apply_process_action(
                        generation,
                        instance_id,
                        &process,
                        action,
                        result,
                        cx,
                    );
                });
            })
            .detach();
        }
        cx.notify();
    }

    pub(crate) fn apply_process_action(
        &mut self,
        generation: u64,
        instance_id: i64,
        process: &OrbitProcess,
        action: ProcessAction,
        result: Result<(), String>,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.orbit.is_current(generation, instance_id) {
            return;
        }
        self.orbit.busy.remove(&process.id);
        if let (Err(message), OrbitState::Ready { error, .. }) = (result, &mut self.orbit.state) {
            *error = Some(format!(
                "Could not {} {}: {message}",
                action.word(),
                process.name
            ));
        }
        self.refresh_processes(cx);
        cx.notify();
    }

    // ─── Render ─────────────────────────────────────────────────────────────

    /// The panel before controls load: what Orbit said, and the one way to ask it.
    fn render_orbit_gate(&mut self, cx: &mut Context<'_, Self>) -> AnyElement {
        let tokens = self.tokens.clone();
        let header = self.panel_header_with_icon(
            orbit_icon(&tokens),
            "Orbit".to_owned(),
            None,
            None,
            false,
            cx,
        );
        let (message, button) = match &self.orbit.state {
            _ if !self.orbit.is_eligible() => ("No Orbit Instance for this page".to_owned(), None),
            OrbitState::Idle => (
                "Orbit controls load only when you ask, for this thread's own Instance.".to_owned(),
                Some("Load Orbit controls"),
            ),
            OrbitState::Loading => ("Checking this page with Orbit…".to_owned(), None),
            OrbitState::Refused(refusal) => (refusal.message(), Some("Try again")),
            OrbitState::Ready { .. } => (String::new(), None),
        };
        let muted = to_hsla(tokens.muted_foreground);
        let body = h_flex()
            .id("laravel-toolbar-orbit-gate")
            .test_support()
            .a11y_group("browser.laravel-toolbar.orbit.gate", message.clone())
            .items_center()
            .gap(px(12.0))
            .px(px(12.0))
            .py(px(10.0))
            .text_size(px(TEXT_PX))
            .child(div().text_color(muted).child(message))
            .children(button.map(|label| {
                chrome::text_button(
                    "laravel-toolbar-orbit-load",
                    Some("superhero/play.svg"),
                    label,
                    &tokens,
                    cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.load_orbit_controls(cx);
                    }),
                )
                .test_support()
                .a11y_button("browser.laravel-toolbar.orbit.load", label)
            }))
            .into_any_element();
        self.panel_shell(PanelId::Orbit, header, false, body)
    }

    pub(super) fn render_orbit_panel(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let tokens = self.tokens.clone();
        let OrbitState::Ready { page, error } = self.orbit.state.clone() else {
            return self.render_orbit_gate(cx);
        };
        // Reopening the panel on a polling tab resumes its timer.
        self.ensure_orbit_polling(cx);
        let processes = self.orbit.processes().to_vec();
        let tab = self.orbit.tab;
        let running = processes
            .iter()
            .filter(|p| p.status == ProcessStatus::Running)
            .count();
        let down: Vec<OrbitProcess> = processes
            .iter()
            .filter(|p| matches!(p.status, ProcessStatus::Stopped | ProcessStatus::Crashed))
            .cloned()
            .collect();
        let restartable: Vec<OrbitProcess> = processes
            .iter()
            .filter(|p| p.status.may_be_up())
            .cloned()
            .collect();

        let actions = (tab == OrbitTab::Processes && !processes.is_empty()).then(|| {
            let start_targets = down.clone();
            let restart_targets = restartable.clone();
            let start = chrome::text_button(
                "laravel-toolbar-start-all",
                Some("superhero/play.svg"),
                "Start all",
                &tokens,
                cx.listener(move |this, _: &ClickEvent, _window, cx| {
                    this.run_process_action(start_targets.clone(), ProcessAction::Start, cx);
                }),
            )
            .test_support()
            .a11y_button("browser.laravel-toolbar.orbit.start-all", "Start all");
            let restart = chrome::text_button(
                "laravel-toolbar-restart-all",
                Some("superhero/retry.svg"),
                "Restart all",
                &tokens,
                cx.listener(move |this, _: &ClickEvent, _window, cx| {
                    this.run_process_action(restart_targets.clone(), ProcessAction::Restart, cx);
                }),
            )
            .test_support()
            .a11y_button("browser.laravel-toolbar.orbit.restart-all", "Restart all");
            let mut group = chrome::toolbar_group(&tokens);
            group = if down.is_empty() {
                group.child(start.opacity(0.5))
            } else {
                group.child(start)
            };
            group = if restartable.is_empty() {
                group.child(restart.opacity(0.5))
            } else {
                group.child(restart)
            };
            group.into_any_element()
        });
        let header = self.panel_header_with_icon(
            orbit_icon(&tokens),
            "Orbit".to_owned(),
            None,
            actions,
            false,
            cx,
        );

        let package_manager = match &self.orbit.deps {
            Load::Ready(data) => data.package_manager.clone(),
            _ => None,
        };
        let tabs = underline_tabs(
            &tokens,
            "orbit",
            tab,
            vec![
                (OrbitTab::Instance, "instance", "Instance".to_owned()),
                (OrbitTab::Processes, "processes", "Processes".to_owned()),
                (OrbitTab::Logs, "logs", "Logs".to_owned()),
                (OrbitTab::Composer, "composer", "Composer".to_owned()),
                (
                    OrbitTab::Javascript,
                    "javascript",
                    package_manager.unwrap_or_else(|| "JavaScript".to_owned()),
                ),
            ],
            |this, tab, cx| this.open_orbit_tab(tab, cx),
            cx,
        );

        let content = match tab {
            OrbitTab::Instance => {
                let count =
                    |status: ProcessStatus| processes.iter().filter(|p| p.status == status).count();
                // Process counts come from the Processes tab's read; the Instance tab reads
                // nothing of its own.
                let stats = matches!(self.orbit.processes, Load::Ready(_)).then(|| {
                    let mut stats = vec![
                        stat(
                            &tokens,
                            "processes",
                            "Processes",
                            processes.len().to_string(),
                            None,
                            Tone::Default,
                        ),
                        stat(
                            &tokens,
                            "running",
                            "Running",
                            running.to_string(),
                            None,
                            Tone::Success,
                        ),
                        stat(
                            &tokens,
                            "stopped",
                            "Stopped",
                            count(ProcessStatus::Stopped).to_string(),
                            None,
                            Tone::Default,
                        ),
                        stat(
                            &tokens,
                            "crashed",
                            "Crashed",
                            count(ProcessStatus::Crashed).to_string(),
                            None,
                            if count(ProcessStatus::Crashed) > 0 {
                                Tone::Danger
                            } else {
                                Tone::Default
                            },
                        ),
                    ];
                    if count(ProcessStatus::Unknown) > 0 {
                        stats.push(stat(
                            &tokens,
                            "unknown",
                            "Unknown",
                            count(ProcessStatus::Unknown).to_string(),
                            None,
                            Tone::Default,
                        ));
                    }
                    stat_strip(&tokens, stats)
                });
                let rows = vec![
                    (
                        "Instance ID".to_owned(),
                        Cell::Text(page.instance_id.to_string()),
                    ),
                    ("Domain".to_owned(), Cell::Mono(page.domain.clone())),
                    (
                        "Node".to_owned(),
                        Cell::Text(page.node_name.unwrap_or_else(|| "–".to_owned())),
                    ),
                ];
                div()
                    .id("laravel-toolbar-orbit-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(stats)
                    .child(key_value_rows(&tokens, "orbit-instance", rows, false))
                    .into_any_element()
            }
            OrbitTab::Processes => self.render_orbit_processes(&processes, error, cx),
            OrbitTab::Logs => self.render_orbit_app_log(cx),
            OrbitTab::Composer | OrbitTab::Javascript => self.render_orbit_dependencies(tab, cx),
        };
        let flush = div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .child(tabs)
            .child(content)
            .into_any_element();
        self.panel_shell(PanelId::Orbit, header, true, flush)
    }

    fn render_orbit_processes(
        &mut self,
        processes: &[OrbitProcess],
        error: Option<String>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let tokens = self.tokens.clone();
        let Some(selected) = self.orbit.selected_process().cloned() else {
            let note = match &self.orbit.processes {
                Load::Idle | Load::Loading => "Reading the processes…".to_owned(),
                Load::Failed(message) => message.clone(),
                Load::Ready(_) => "This Orbit Instance runs no processes".to_owned(),
            };
            return empty_row(&tokens, "orbit-no-processes", &note);
        };
        let muted = to_hsla(tokens.muted_foreground);
        let hover = hsla_alpha(tokens.foreground, 0.04);
        let mut list = div()
            .id("laravel-toolbar-orbit-process-list")
            .w(px(288.0))
            .flex_shrink_0()
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(to_hsla(tokens.border));
        for process in processes {
            let up = process.status.may_be_up();
            let busy = self.orbit.busy.contains(&process.id);
            let marker = match process.status {
                ProcessStatus::Running => to_hsla(tokens.success),
                ProcessStatus::Starting => to_hsla(tokens.info),
                ProcessStatus::Crashed => to_hsla(tokens.destructive),
                ProcessStatus::Stopped => hsla_alpha(tokens.muted_foreground, 0.5),
                ProcessStatus::Unknown => muted,
            };
            let usage = [
                process.cpu.map(|cpu| format!("{cpu:.1}% CPU")),
                process.memory_bytes.map(|bytes| format_bytes(bytes as i64)),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            let second = if process.status == ProcessStatus::Unknown {
                "status unknown".to_owned()
            } else if process.status == ProcessStatus::Running && !usage.is_empty() {
                usage.join(" · ")
            } else {
                process.status.label().to_owned()
            };
            let id = process.id;
            let name = process.name.clone();
            let stop_or_start = if up {
                let target = process.clone();
                chrome::icon_button(
                    SharedString::from(format!("orbit-stop-{id}")),
                    "superhero/stop.svg",
                    &tokens,
                    busy,
                    cx.listener(move |this, _: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        this.run_process_action(vec![target.clone()], ProcessAction::Stop, cx);
                    }),
                )
                .test_support()
                .a11y_button(
                    format!("browser.laravel-toolbar.orbit.process.{id}.stop"),
                    format!("Stop {name}"),
                )
            } else {
                let target = process.clone();
                chrome::icon_button(
                    SharedString::from(format!("orbit-start-{id}")),
                    "superhero/play.svg",
                    &tokens,
                    busy,
                    cx.listener(move |this, _: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        this.run_process_action(vec![target.clone()], ProcessAction::Start, cx);
                    }),
                )
                .test_support()
                .a11y_button(
                    format!("browser.laravel-toolbar.orbit.process.{id}.start"),
                    format!("Start {name}"),
                )
            };
            let target = process.clone();
            let restart = chrome::icon_button(
                SharedString::from(format!("orbit-restart-{id}")),
                "superhero/retry.svg",
                &tokens,
                busy || !up,
                cx.listener(move |this, _: &ClickEvent, _window, cx| {
                    cx.stop_propagation();
                    this.run_process_action(vec![target.clone()], ProcessAction::Restart, cx);
                }),
            )
            .test_support()
            .a11y_button(
                format!("browser.laravel-toolbar.orbit.process.{id}.restart"),
                format!("Restart {name}"),
            );
            let mut row = h_flex()
                .id(SharedString::from(format!("orbit-process-{id}")))
                .test_support()
                .a11y_button(
                    format!("browser.laravel-toolbar.orbit.process.{id}"),
                    process.name.clone(),
                )
                .w_full()
                .items_center()
                .gap(px(8.0))
                .py(px(10.0))
                .pr(px(6.0))
                .pl(px(12.0))
                .text_size(px(TEXT_PX))
                .border_b_1()
                .border_color(to_hsla(tokens.border))
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                    this.orbit.selected = Some(id);
                    this.orbit.last_process_log = None;
                    this.read_process_log(cx);
                    cx.notify();
                }))
                .child(parts::row_marker(marker, 32.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .font_family(MONO)
                                .child(process.name.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(SMALL_PX))
                                .text_color(muted)
                                .child(second),
                        ),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .child(stop_or_start)
                        .child(restart),
                );
            if process.id == selected.id {
                row = row.bg(to_hsla(tokens.accent));
            }
            list = list.child(row);
        }

        let can_follow = selected.status.may_be_up();
        let following = self.orbit.follow_process && can_follow;
        let log_state = if self.orbit.process_log.0 == Some(selected.id) {
            self.orbit.process_log.1.clone()
        } else {
            ProcessLog::Reading
        };
        let log_text = match &log_state {
            ProcessLog::Ready(text) => Some(text.clone()),
            _ => None,
        };
        let follow_button = h_flex()
            .id("laravel-toolbar-orbit-follow")
            .test_support()
            .a11y_button(
                "browser.laravel-toolbar.orbit.follow",
                if following { "Following" } else { "Follow" },
            )
            .h(px(24.0))
            .items_center()
            .gap(px(6.0))
            .px(px(8.0))
            .rounded(px(6.0))
            .text_size(px(TEXT_PX))
            .font_weight(FontWeight::MEDIUM)
            .when(can_follow, |el| el.cursor_pointer())
            .when(!can_follow, |el| el.opacity(0.5))
            .text_color(if following {
                to_hsla(tokens.success_foreground)
            } else {
                muted
            })
            .when(following, |el| el.bg(hsla_alpha(tokens.success, 0.15)))
            .when(following, |el| {
                el.child(
                    div()
                        .size(px(6.0))
                        .rounded_full()
                        .bg(to_hsla(tokens.success)),
                )
            })
            .child(if following { "Following" } else { "Follow" })
            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                if can_follow {
                    this.orbit.follow_process = !this.orbit.follow_process;
                    cx.notify();
                }
            }));
        let retry = chrome::icon_button(
            "laravel-toolbar-orbit-retry",
            "superhero/retry.svg",
            &tokens,
            false,
            cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.orbit.last_process_log = None;
                this.orbit.process_log.1 = ProcessLog::Reading;
                this.read_process_log(cx);
                cx.notify();
            }),
        )
        .test_support()
        .a11y_button(
            "browser.laravel-toolbar.orbit.read-again",
            "Read the log again",
        );
        let copy_text = log_text.clone().unwrap_or_default();
        let copy = chrome::icon_button(
            "laravel-toolbar-orbit-copy-log",
            "superhero/copy.svg",
            &tokens,
            log_text.is_none(),
            move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone())),
        )
        .test_support()
        .a11y_button("browser.laravel-toolbar.orbit.copy-log", "Copy log");
        let head = h_flex()
            .h(px(36.0))
            .flex_shrink_0()
            .items_center()
            .gap(px(8.0))
            .pl(px(12.0))
            .pr(px(6.0))
            .text_size(px(TEXT_PX))
            .border_b_1()
            .border_color(to_hsla(tokens.border))
            .child(div().font_family(MONO).child(selected.name.clone()))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_family(MONO)
                    .text_color(muted)
                    .child(selected.command.unwrap_or_default()),
            )
            .child(
                h_flex()
                    .ml_auto()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(2.0))
                    .child(follow_button)
                    .children(
                        (!following && matches!(log_state, ProcessLog::Ready(_))).then(|| {
                            h_flex()
                                .items_center()
                                .child(
                                    div()
                                        .px(px(4.0))
                                        .text_size(px(SMALL_PX))
                                        .text_color(muted)
                                        .child("One-time tail"),
                                )
                                .child(retry)
                        }),
                    )
                    .child(copy),
            );

        let lines_body = match &log_state {
            ProcessLog::Failed(message) => h_flex()
                .items_center()
                .gap(px(8.0))
                .px(px(12.0))
                .child(
                    div()
                        .text_color(to_hsla(tokens.destructive))
                        .child(message.clone()),
                )
                .child(
                    chrome::text_button(
                        "laravel-toolbar-orbit-log-retry",
                        Some("superhero/retry.svg"),
                        "Retry",
                        &tokens,
                        cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.orbit.process_log.1 = ProcessLog::Reading;
                            this.read_process_log(cx);
                            cx.notify();
                        }),
                    )
                    .test_support()
                    .a11y_button("browser.laravel-toolbar.orbit.log-retry", "Retry"),
                )
                .into_any_element(),
            ProcessLog::Reading => div()
                .px(px(12.0))
                .text_color(muted)
                .child("Reading the log… Orbit can take a few seconds.")
                .into_any_element(),
            ProcessLog::Ready(text) => self.log_lines(&parse_log_lines(text), "No log lines yet"),
        };
        let log_pane = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(head)
            .children(error.map(|message| {
                div()
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(8.0))
                    .text_size(px(TEXT_PX))
                    .text_color(to_hsla(tokens.destructive))
                    .border_b_1()
                    .border_color(to_hsla(tokens.border))
                    .child(message)
            }))
            .child(
                div()
                    .id("laravel-toolbar-orbit-process-log")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.orbit.process_scroll)
                    .py(px(8.0))
                    .child(lines_body),
            );
        h_flex()
            .flex_1()
            .min_h_0()
            .child(list)
            .child(log_pane)
            .into_any_element()
    }

    /// Log lines: a muted time, level words coloured, the rest as written.
    fn log_lines(&self, lines: &[LogLine], empty: &str) -> AnyElement {
        let tokens = &self.tokens;
        if lines.is_empty() {
            return div()
                .px(px(12.0))
                .text_color(to_hsla(tokens.muted_foreground))
                .child(empty.to_owned())
                .into_any_element();
        }
        let hover = hsla_alpha(tokens.foreground, 0.04);
        let mut column = div()
            .flex()
            .flex_col()
            .font_family(MONO)
            .text_size(px(TEXT_PX))
            .line_height(px(20.0));
        for line in lines {
            let mut text = h_flex().flex_wrap().min_w_0();
            for (piece, level) in split_log_levels(&line.text) {
                let color = level.map(|level| match level {
                    "INFO" => to_hsla(tokens.info_foreground),
                    "WARN" | "WARNING" => to_hsla(tokens.warning_foreground),
                    "ERROR" | "FAIL" | "FAILED" => to_hsla(tokens.destructive),
                    "DONE" => to_hsla(tokens.success_foreground),
                    _ => to_hsla(tokens.muted_foreground),
                });
                text = text.child(match color {
                    Some(color) => div().text_color(color).child(piece),
                    None => div().child(piece),
                });
            }
            column = column.child(
                h_flex()
                    .id(SharedString::from(format!("log-line-{}", line.id)))
                    .items_start()
                    .gap(px(12.0))
                    .px(px(12.0))
                    .py(px(2.0))
                    .hover(move |s| s.bg(hover))
                    .children(line.time.clone().map(|time| {
                        div()
                            .flex_shrink_0()
                            .text_color(to_hsla(tokens.muted_foreground))
                            .child(time)
                    }))
                    .child(text),
            );
        }
        column.into_any_element()
    }

    fn render_orbit_app_log(&mut self, cx: &mut Context<'_, Self>) -> AnyElement {
        let tokens = self.tokens.clone();
        let muted = to_hsla(tokens.muted_foreground);
        let following = self.orbit.follow_app;
        let log = self.orbit.app_log.clone();
        let status = if !following {
            "Paused"
        } else if log.refreshing {
            "Refreshing"
        } else {
            "Connecting…"
        };
        let copy_text = log.text.clone();
        let toggle = chrome::text_button(
            "laravel-toolbar-orbit-app-follow",
            Some(if following {
                "superhero/stop.svg"
            } else {
                "superhero/play.svg"
            }),
            if following { "Pause" } else { "Follow" },
            &tokens,
            cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.orbit.follow_app = !this.orbit.follow_app;
                this.orbit.last_app_log = None;
                cx.notify();
            }),
        )
        .test_support()
        .a11y_button(
            "browser.laravel-toolbar.orbit.app-follow",
            if following { "Pause" } else { "Follow" },
        );
        let copy = chrome::icon_button(
            "laravel-toolbar-orbit-copy-app-log",
            "superhero/copy.svg",
            &tokens,
            log.text.is_empty(),
            move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone())),
        )
        .test_support()
        .a11y_button(
            "browser.laravel-toolbar.orbit.copy-app-log",
            "Copy application log",
        );
        let head = h_flex()
            .h(px(36.0))
            .flex_shrink_0()
            .items_center()
            .gap(px(8.0))
            .px(px(12.0))
            .text_size(px(TEXT_PX))
            .border_b_1()
            .border_color(to_hsla(tokens.border))
            .child(
                div()
                    .font_family(MONO)
                    .text_color(muted)
                    .child("storage/logs/laravel.log"),
            )
            .child(
                h_flex()
                    .ml_auto()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(SMALL_PX))
                            .text_color(muted)
                            .child(status),
                    )
                    .child(toggle)
                    .child(copy),
            );
        let lines = parse_log_lines(&log.text);
        let empty = if log.refreshing {
            "No log lines yet"
        } else {
            "Reading the application log…"
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(head)
            .children(log.error.map(|message| {
                div()
                    .px(px(12.0))
                    .py(px(8.0))
                    .text_size(px(TEXT_PX))
                    .text_color(to_hsla(tokens.destructive))
                    .border_b_1()
                    .border_color(to_hsla(tokens.border))
                    .child(message)
            }))
            .child(
                div()
                    .id("laravel-toolbar-orbit-app-log")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.orbit.app_scroll)
                    .py(px(8.0))
                    .child(self.log_lines(&lines, empty)),
            )
            .into_any_element()
    }

    fn render_orbit_dependencies(
        &mut self,
        tab: OrbitTab,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let tokens = self.tokens.clone();
        let (packages, note) = match &self.orbit.deps {
            Load::Idle | Load::Loading => (None, "Loading dependencies…".to_owned()),
            Load::Failed(message) => (None, message.clone()),
            Load::Ready(data) => {
                let (list, error) = if tab == OrbitTab::Composer {
                    (data.composer.clone(), data.composer_error.clone())
                } else {
                    (data.javascript.clone(), data.javascript_error.clone())
                };
                (
                    list,
                    error.unwrap_or_else(|| {
                        "No saved inventory. Run an Orbit dependency scan for this instance."
                            .to_owned()
                    }),
                )
            }
        };
        let Some(packages) = packages else {
            return empty_row(&tokens, "orbit-deps-empty", &note);
        };
        if packages.is_empty() {
            let name = if tab == OrbitTab::Composer {
                "Composer"
            } else {
                "JavaScript"
            };
            return empty_row(
                &tokens,
                "orbit-deps-none",
                &format!("No {name} dependencies"),
            );
        }
        let sorted = sort_table_rows(
            &packages,
            self.orbit.deps_sort.as_ref(),
            |dependency, column| {
                Some(SortValue::Text(match column {
                    "name" => dependency.name.clone(),
                    "version" => dependency.version.clone(),
                    "constraint" => return dependency.constraint.clone().map(SortValue::Text),
                    _ => if dependency.development {
                        "Dev"
                    } else {
                        "Production"
                    }
                    .to_owned(),
                }))
            },
        );
        let sort = self.orbit.deps_sort.clone();
        let sorter = |column: &'static str,
                      label: &'static str,
                      width: Width,
                      cx: &mut Context<'_, Self>| {
            sort_header(
                &tokens,
                "dependencies",
                column,
                label,
                sort.as_ref(),
                width,
                Align::Left,
                move |this, _cx| {
                    this.orbit.deps_sort = next_table_sort(this.orbit.deps_sort.as_ref(), column);
                },
                cx,
            )
        };
        let head = vec![
            sorter("name", "Package", Width::Flex, cx),
            sorter("version", "Version", Width::Fixed(112.0), cx),
            sorter("constraint", "Requirement", Width::Fixed(112.0), cx),
            sorter("type", "Type", Width::Fixed(96.0), cx),
        ];
        let muted = to_hsla(tokens.muted_foreground);
        let mut list = div()
            .flex()
            .flex_col()
            .w_full()
            .child(head_row(&tokens, head));
        for dependency in sorted {
            list = list.child(
                body_row(
                    &tokens,
                    vec![
                        cell(
                            Width::Flex,
                            Align::Left,
                            div()
                                .truncate()
                                .font_family(MONO)
                                .child(dependency.name.clone()),
                        ),
                        cell(
                            Width::Fixed(112.0),
                            Align::Left,
                            div().font_family(MONO).child(dependency.version.clone()),
                        ),
                        cell(
                            Width::Fixed(112.0),
                            Align::Left,
                            div().font_family(MONO).text_color(muted).child(
                                dependency
                                    .constraint
                                    .clone()
                                    .unwrap_or_else(|| "–".to_owned()),
                            ),
                        ),
                        cell(
                            Width::Fixed(96.0),
                            Align::Left,
                            div().text_color(muted).child(if dependency.development {
                                "Dev"
                            } else {
                                "Production"
                            }),
                        ),
                    ],
                )
                .id(SharedString::from(format!("dependency-{}", dependency.id)))
                .test_support()
                .a11y_group(
                    format!("browser.laravel-toolbar.dependency.{}", dependency.id),
                    dependency.name.clone(),
                ),
            );
        }
        div()
            .id("laravel-toolbar-orbit-deps-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(list)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use conn_web_toolbar::orbit::{OrbitDependencies, OrbitPage, OrbitProcess, OrbitRefusal};
    use gpui_kit::{AnyWindowHandle, Entity, TestAppContext};

    use super::{Load, OrbitState, OrbitTab, page_domain};
    use crate::render_tests::{has, mount, payload};
    use crate::{PanelId, WebToolbar};

    #[test]
    fn only_dotted_names_can_be_orbit_domains() {
        assert_eq!(
            page_domain("https://dlf.test/posts?x=1").as_deref(),
            Some("dlf.test")
        );
        assert_eq!(
            page_domain("https://DLF.test/").as_deref(),
            Some("dlf.test")
        );
        assert_eq!(page_domain("http://localhost:8000/"), None);
        assert_eq!(page_domain("http://127.0.0.1/"), None);
        assert_eq!(page_domain("about:blank"), None);
        assert_eq!(page_domain("file:///tmp/x.html"), None);
    }

    fn page(domain: &str, instance_id: i64) -> OrbitPage {
        OrbitPage {
            domain: domain.to_owned(),
            instance_id,
            node_name: Some("beast".to_owned()),
        }
    }

    fn process(id: i64) -> OrbitProcess {
        OrbitProcess {
            id,
            name: format!("p{id}"),
            command: None,
            status: conn_web_toolbar::orbit::ProcessStatus::Running,
            cpu: None,
            memory_bytes: None,
        }
    }

    fn run<R>(
        cx: &mut TestAppContext,
        bar: &Entity<WebToolbar>,
        f: impl FnOnce(&mut WebToolbar, &mut gpui_kit::Context<'_, WebToolbar>) -> R,
    ) -> R {
        cx.update(|cx| bar.update(cx, f))
    }

    fn generation(cx: &mut TestAppContext, bar: &Entity<WebToolbar>) -> u64 {
        cx.update(|cx| bar.read(cx).orbit.generation_for_test())
    }

    fn calls(cx: &mut TestAppContext, bar: &Entity<WebToolbar>) -> Vec<&'static str> {
        run(cx, bar, |bar, _| {
            std::mem::take(&mut bar.orbit.calls_for_test)
        })
    }

    fn state(cx: &mut TestAppContext, bar: &Entity<WebToolbar>) -> OrbitState {
        cx.update(|cx| bar.read(cx).orbit.state.clone())
    }

    /// A page of `domain` with diagnostics, the thread on `env-27`, and the Orbit panel open.
    fn on_page(cx: &mut TestAppContext, domain: &str) -> (AnyWindowHandle, Entity<WebToolbar>) {
        let (window, bar) = mount(cx);
        let url = format!("https://{domain}/");
        run(cx, &bar, |bar, cx| {
            bar.set_environment("env-27".to_owned(), cx);
            bar.on_page_data(Some(payload()), &url, cx);
            bar.toggle(PanelId::Orbit, cx);
        });
        assert!(calls(cx, &bar).is_empty(), "nothing asked before the user");
        (window, bar)
    }

    /// Loads controls for Instance 27 as the user would, answering the lookup.
    fn load_ready(cx: &mut TestAppContext, bar: &Entity<WebToolbar>, domain: &str) -> u64 {
        run(cx, bar, |bar, cx| bar.load_orbit_controls(cx));
        assert_eq!(calls(cx, bar), ["resolve"]);
        assert_eq!(state(cx, bar), OrbitState::Loading);
        let generation = generation(cx, bar);
        let page = page(domain, 27);
        run(cx, bar, |bar, cx| {
            bar.apply_orbit_authorization(generation, Ok(page), cx);
        });
        assert!(matches!(state(cx, bar), OrbitState::Ready { .. }));
        generation
    }

    #[gpui_kit::test]
    fn each_tab_reads_only_its_own_data_when_it_opens(cx: &mut TestAppContext) {
        let (window, bar) = on_page(cx, "dlf.test");
        let generation = load_ready(cx, &bar, "dlf.test");
        assert!(calls(cx, &bar).is_empty(), "the Instance tab reads nothing");
        assert!(has(cx, window, "Instance ID"));

        run(cx, &bar, |bar, cx| {
            bar.open_orbit_tab(OrbitTab::Composer, cx)
        });
        assert_eq!(calls(cx, &bar), ["dependencies"]);
        run(cx, &bar, |bar, cx| {
            bar.open_orbit_tab(OrbitTab::Javascript, cx)
        });
        assert!(
            calls(cx, &bar).is_empty(),
            "one inventory read serves both tabs"
        );
        run(cx, &bar, |bar, cx| {
            bar.apply_dependencies(generation, 27, Ok(OrbitDependencies::default()), cx);
        });
        run(cx, &bar, |bar, cx| {
            bar.open_orbit_tab(OrbitTab::Composer, cx)
        });
        assert!(calls(cx, &bar).is_empty(), "read once");

        run(cx, &bar, |bar, cx| bar.open_orbit_tab(OrbitTab::Logs, cx));
        assert_eq!(calls(cx, &bar), ["app-log"]);

        run(cx, &bar, |bar, cx| {
            bar.open_orbit_tab(OrbitTab::Processes, cx)
        });
        assert_eq!(calls(cx, &bar), ["processes"]);
        run(cx, &bar, |bar, cx| {
            bar.apply_processes(generation, 27, Ok(vec![process(4)]), cx);
        });
        assert_eq!(
            calls(cx, &bar),
            ["process-log"],
            "the selected process's tail"
        );
        assert!(has(cx, window, "Stop p4"));

        run(cx, &bar, |bar, cx| {
            bar.open_orbit_tab(OrbitTab::Instance, cx)
        });
        assert!(calls(cx, &bar).is_empty());
        assert!(has(cx, window, "Timings"), "diagnostics stay");
    }

    #[gpui_kit::test]
    fn polling_stops_once_its_tab_is_hidden(cx: &mut TestAppContext) {
        let (_window, bar) = on_page(cx, "dlf.test");
        let generation = load_ready(cx, &bar, "dlf.test");
        assert!(
            !run(cx, &bar, |bar, _| bar.orbit_should_poll()),
            "Instance tab"
        );
        run(cx, &bar, |bar, cx| bar.open_orbit_tab(OrbitTab::Logs, cx));
        assert!(run(cx, &bar, |bar, _| bar.orbit_should_poll()));
        assert_eq!(run(cx, &bar, |bar, _| bar.orbit.polling), Some(generation));
        // Another tab that does not poll: the loop ends at its next tick.
        run(cx, &bar, |bar, cx| {
            bar.open_orbit_tab(OrbitTab::Composer, cx)
        });
        assert!(!run(cx, &bar, |bar, cx| bar.orbit_tick(generation, cx)));
        assert_eq!(run(cx, &bar, |bar, _| bar.orbit.polling), None);
        // Back on Logs, then the panel closes: the loop ends and reads nothing more.
        run(cx, &bar, |bar, cx| bar.open_orbit_tab(OrbitTab::Logs, cx));
        calls(cx, &bar);
        run(cx, &bar, |bar, cx| bar.toggle(PanelId::Orbit, cx));
        assert!(!run(cx, &bar, |bar, _| bar.orbit_should_poll()));
        assert!(!run(cx, &bar, |bar, cx| bar.orbit_tick(generation, cx)));
        assert!(calls(cx, &bar).is_empty());
    }

    #[gpui_kit::test]
    fn a_reply_from_before_a_b_a_domain_switch_is_dropped(cx: &mut TestAppContext) {
        let (window, bar) = on_page(cx, "a.test");
        run(cx, &bar, |bar, cx| bar.load_orbit_controls(cx));
        let first = generation(cx, &bar);
        calls(cx, &bar);
        // A -> B -> A before the lookup answers.
        run(cx, &bar, |bar, cx| {
            bar.on_page_data(Some(payload()), "https://b.test/", cx);
            bar.on_page_data(Some(payload()), "https://a.test/", cx);
        });
        assert_eq!(
            state(cx, &bar),
            OrbitState::Idle,
            "the old lookup is forgotten"
        );
        run(cx, &bar, |bar, cx| {
            bar.apply_orbit_authorization(first, Ok(page("a.test", 27)), cx);
        });
        assert_eq!(
            state(cx, &bar),
            OrbitState::Idle,
            "the late answer is dropped"
        );
        // A failure from that lookup arriving late is dropped as well.
        run(cx, &bar, |bar, cx| {
            bar.apply_orbit_authorization(first, Err(OrbitRefusal::Denied), cx);
        });
        assert_eq!(state(cx, &bar), OrbitState::Idle);
        // The new lookup is the only one that counts, and old reads cannot fill its tabs.
        let current = load_ready(cx, &bar, "a.test");
        assert_ne!(current, first);
        run(cx, &bar, |bar, cx| {
            bar.open_orbit_tab(OrbitTab::Processes, cx)
        });
        run(cx, &bar, |bar, cx| {
            bar.apply_processes(first, 27, Ok(vec![process(9)]), cx);
            bar.apply_dependencies(first, 27, Ok(OrbitDependencies::default()), cx);
            bar.apply_app_log(first, 27, Ok("old".to_owned()), cx);
        });
        let tool = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let orbit = &bar.read(cx).orbit;
                (
                    orbit.processes.clone(),
                    orbit.deps.clone(),
                    orbit.app_log.text.clone(),
                )
            })
        };
        let (processes, deps, app_log) = tool(cx);
        assert_eq!(processes, Load::Loading);
        assert_eq!(deps, Load::Idle);
        assert_eq!(app_log, "");
        // The current read lands; then a stale process log for the same process id is dropped.
        run(cx, &bar, |bar, cx| {
            bar.apply_processes(current, 27, Ok(vec![process(9)]), cx);
            bar.apply_process_log(first, 27, 9, Ok("stale".to_owned()), cx);
        });
        assert_eq!(
            cx.update(|cx| bar.read(cx).orbit.process_log.clone()),
            (Some(9), super::ProcessLog::Reading)
        );
        run(cx, &bar, |bar, cx| {
            bar.apply_process_log(current, 27, 9, Ok("fresh".to_owned()), cx);
        });
        assert_eq!(
            cx.update(|cx| bar.read(cx).orbit.process_log.clone()),
            (Some(9), super::ProcessLog::Ready("fresh".to_owned()))
        );
        assert!(has(cx, window, "Timings"));
    }

    #[gpui_kit::test]
    fn a_new_environment_on_the_same_domain_clears_controls_and_late_replies(
        cx: &mut TestAppContext,
    ) {
        let (window, bar) = on_page(cx, "dlf.test");
        let generation = load_ready(cx, &bar, "dlf.test");
        run(cx, &bar, |bar, cx| {
            bar.open_orbit_tab(OrbitTab::Processes, cx)
        });
        run(cx, &bar, |bar, cx| {
            bar.apply_processes(generation, 27, Ok(vec![process(4)]), cx);
        });
        assert!(has(cx, window, "Stop p4"));
        assert_eq!(calls(cx, &bar), ["processes", "process-log"]);
        run(cx, &bar, |bar, cx| {
            bar.set_environment("env-28".to_owned(), cx)
        });
        assert_eq!(state(cx, &bar), OrbitState::Idle);
        assert!(!has(cx, window, "Stop p4"), "old actions are gone");
        assert!(has(cx, window, "Load Orbit controls"));
        let process = process(4);
        run(cx, &bar, |bar, cx| {
            bar.apply_processes(generation, 27, Ok(vec![process.clone()]), cx);
            bar.apply_process_action(
                generation,
                27,
                &process,
                conn_web_toolbar::orbit::ProcessAction::Stop,
                Err("refused".to_owned()),
                cx,
            );
            bar.apply_app_log(generation, 27, Err("late failure".to_owned()), cx);
        });
        assert_eq!(state(cx, &bar), OrbitState::Idle);
        assert_eq!(
            cx.update(|cx| bar.read(cx).orbit.processes.clone()),
            Load::Idle
        );
        assert_eq!(
            cx.update(|cx| bar.read(cx).orbit.app_log.error.clone()),
            None
        );
        assert!(
            calls(cx, &bar).is_empty(),
            "a stale write reply refreshes nothing"
        );
        assert!(has(cx, window, "Timings"));
    }

    #[gpui_kit::test]
    fn every_refusal_keeps_diagnostics_and_offers_a_retry(cx: &mut TestAppContext) {
        let (window, bar) = on_page(cx, "dlf.test");
        for refusal in [
            OrbitRefusal::EnvironmentWithoutInstance,
            OrbitRefusal::NotServed,
            OrbitRefusal::Denied,
            OrbitRefusal::Mismatch,
            OrbitRefusal::Unavailable("offline".to_owned()),
        ] {
            run(cx, &bar, |bar, cx| bar.load_orbit_controls(cx));
            assert_eq!(calls(cx, &bar), ["resolve"]);
            let generation = generation(cx, &bar);
            let message = refusal.message();
            run(cx, &bar, |bar, cx| {
                bar.apply_orbit_authorization(generation, Err(refusal.clone()), cx);
            });
            assert_eq!(state(cx, &bar), OrbitState::Refused(refusal));
            assert!(has(cx, window, &message), "{message}");
            assert!(has(cx, window, "Try again"));
            assert!(has(cx, window, "Orbit"), "the entry stays");
            assert!(has(cx, window, "Timings"), "diagnostics stay");
            assert!(!has(cx, window, "Instance ID"), "no controls");
        }
    }

    #[gpui_kit::test]
    fn a_lookup_answered_for_another_domain_is_dropped(cx: &mut TestAppContext) {
        let (_window, bar) = on_page(cx, "dlf.test");
        run(cx, &bar, |bar, cx| bar.load_orbit_controls(cx));
        let generation = generation(cx, &bar);
        run(cx, &bar, |bar, cx| {
            bar.apply_orbit_authorization(generation, Ok(page("other.test", 27)), cx);
        });
        assert_eq!(state(cx, &bar), OrbitState::Loading);
    }
}
