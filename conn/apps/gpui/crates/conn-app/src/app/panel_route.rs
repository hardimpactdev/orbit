//! Showing an interactive Orbit task's preview in a hosted web panel (slice 8D-3).
//!
//! Browser tabs stay the default place for a task preview (8D-2). A hosted panel
//! (`PanelDriver::Orbit`) of the task's Project switches to the preview only when the user chooses
//! "Preview in <panel>" for that task. The switch:
//!
//! 1. reads the task from Hub afresh and authorizes its preview for the asking thread
//!    ([`authorize_preview`]), and resolves the panel strictly by its canonical id and numeric
//!    `orbitProjectId`;
//! 2. checks the preview's health with a bounded [`PreviewHealthProbe`]: HTTP 2xx/3xx always, and
//!    Vite's HMR WebSocket only when the page loads Vite's client;
//! 3. reads the task again, and checks the request, the panel and the bound profile once more;
//! 4. claims the panel's route on the synced profile with Hub's versioned `sections.panels`
//!    compare-and-set ([`OrbitProfileClient::claim_panel_route`]).
//!
//! A claim is tracked here, and its `routeOwner` also lives on the profile row. Once a fresh read
//! shows the task finishing or ended (Finish or Cancel), the route is restored with a conditional
//! compare-and-set ([`OrbitProfileClient::restore_panel_route`]). Claims are reconciled on start,
//! on every profile read (which a realtime reconnect triggers) and on task invalidations. A task
//! read that fails restores nothing.

use std::sync::Arc;
use std::time::Duration;

use conn_desktop::orbit::profile::{
    HostedPanelRoute, PanelRouteClaim, PanelRouteClaimRequest, PanelRouteOwner, PanelRouteRefusal,
    PanelRouteRestore,
};
use conn_desktop::orbit::tasks::{PreviewRequest, TaskPreview, authorize_preview};
use conn_desktop::orbit::{
    OrbitProfileClient, ProfileError, ProfileResult, TaskDetail, TasksInvalidation,
};
use conn_state::PanelOwner;
use futures::future::BoxFuture;
use gpui_kit::Context;

use super::ConnApp;

/// How long each probe step (the page, then Vite's live reload) may take.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
/// The most of a page the probe reads to look for Vite's client.
const PROBE_BODY_LIMIT: usize = 512 * 1024;
/// A page that names either loads Vite's client, which opens the HMR WebSocket.
const VITE_MARKERS: [&str; 2] = ["/@vite/client", "/__orbit/vite"];
/// Where an Orbit managed preview's Vite client opens its HMR WebSocket (`managed-preview.ts`).
const VITE_HMR_PATH: &str = "/__orbit/vite/";

/// What a probe's page read answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProbeResponse {
    pub(crate) status: u16,
    pub(crate) body: String,
}

/// The network under a [`PreviewHealthProbe`]: tests give the probe their own.
pub(crate) trait PreviewProbeTransport: Send + Sync {
    /// `GET url` without following redirects.
    fn get(&self, url: &str) -> BoxFuture<'static, Result<ProbeResponse, String>>;
    /// Opens a WebSocket to `url` and closes it once the upgrade succeeded.
    fn upgrade(&self, url: &str) -> BoxFuture<'static, Result<(), String>>;
}

/// What a healthy preview showed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewHealth {
    /// The page answered; it does not load Vite, so no WebSocket was opened.
    Http,
    /// The page answered and Vite's HMR WebSocket upgraded.
    HttpAndHmr,
}

/// Checks a task preview before a hosted panel switches to it. Every step is bounded by its
/// timeout, so a preview that hangs refuses the switch instead of holding it.
#[derive(Clone)]
pub(crate) struct PreviewHealthProbe {
    transport: Arc<dyn PreviewProbeTransport>,
    timeout: Duration,
}

impl PreviewHealthProbe {
    pub(crate) fn new(transport: Arc<dyn PreviewProbeTransport>, timeout: Duration) -> Self {
        Self { transport, timeout }
    }

    fn live() -> Self {
        Self::new(Arc::new(LiveProbeTransport::new()), PROBE_TIMEOUT)
    }

    /// The page must answer 2xx or 3xx. When it references Vite's client, Vite's HMR WebSocket at
    /// `wss://<host>/__orbit/vite/` must upgrade too; any other page opens no WebSocket. Runs on
    /// a Tokio runtime.
    pub(crate) async fn check(&self, preview_url: &str) -> Result<PreviewHealth, String> {
        let response = tokio::time::timeout(self.timeout, self.transport.get(preview_url))
            .await
            .map_err(|_| "the preview did not answer in time".to_owned())?
            .map_err(|error| format!("the preview did not answer: {error}"))?;
        if !(200..400).contains(&response.status) {
            return Err(format!("the preview answered HTTP {}", response.status));
        }
        if !references_vite(&response.body) {
            return Ok(PreviewHealth::Http);
        }
        let hmr = hmr_url(preview_url).ok_or("the preview address has no host")?;
        tokio::time::timeout(self.timeout, self.transport.upgrade(&hmr))
            .await
            .map_err(|_| "Vite's live reload did not answer in time".to_owned())?
            .map_err(|error| format!("Vite's live reload is not reachable: {error}"))?;
        Ok(PreviewHealth::HttpAndHmr)
    }
}

/// Whether a page loads Vite's client.
pub(crate) fn references_vite(body: &str) -> bool {
    VITE_MARKERS.iter().any(|marker| body.contains(marker))
}

/// `wss://<host>[:port]/__orbit/vite/` for an `https` preview.
pub(crate) fn hmr_url(preview_url: &str) -> Option<String> {
    let url = url::Url::parse(preview_url.trim()).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("wss://{host}:{port}{VITE_HMR_PATH}"),
        None => format!("wss://{host}{VITE_HMR_PATH}"),
    })
}

/// The probe's network in the app.
struct LiveProbeTransport {
    http: Result<reqwest::Client, String>,
}

impl LiveProbeTransport {
    fn new() -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(PROBE_TIMEOUT)
            .build()
            .map_err(|error| error.to_string());
        Self { http }
    }
}

impl PreviewProbeTransport for LiveProbeTransport {
    fn get(&self, url: &str) -> BoxFuture<'static, Result<ProbeResponse, String>> {
        let http = self.http.clone();
        let url = url.to_owned();
        Box::pin(async move {
            let mut response = http?
                .get(url)
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let status = response.status().as_u16();
            let mut body = Vec::new();
            while body.len() < PROBE_BODY_LIMIT
                && let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())?
            {
                body.extend_from_slice(&chunk);
            }
            body.truncate(PROBE_BODY_LIMIT);
            Ok(ProbeResponse {
                status,
                body: String::from_utf8_lossy(&body).into_owned(),
            })
        })
    }

    fn upgrade(&self, url: &str) -> BoxFuture<'static, Result<(), String>> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
        use tokio_tungstenite::tungstenite::http::HeaderValue;
        let url = url.to_owned();
        Box::pin(async move {
            let mut request = url
                .into_client_request()
                .map_err(|error| error.to_string())?;
            // Vite accepts an upgrade only for its own subprotocols; `vite-ping` is the one its
            // client uses to ask whether the server is up.
            request.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static("vite-ping"),
            );
            let (mut socket, _) = tokio_tungstenite::connect_async(request)
                .await
                .map_err(|error| error.to_string())?;
            let _ = socket.close(None).await;
            Ok(())
        })
    }
}

/// A task preview this app authorized for a thread, which the thread's preview bar offers to
/// hosted panels of the task's Project. One per thread: a newer task's preview replaces it, so
/// the offer never carries over to another task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviewOffer {
    pub(crate) task_id: i64,
    pub(crate) project_id: i64,
    pub(crate) preview: TaskPreview,
}

/// A claim to restore once its task finishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrackedRoute {
    pub(crate) profile_id: i64,
    pub(crate) panel_id: String,
    pub(crate) owner: PanelRouteOwner,
}

/// Hosted panel preview switching and the claims it made.
#[derive(Default)]
pub(crate) struct HostedPanelRoutes {
    offers: std::collections::HashMap<PanelOwner, PreviewOffer>,
    tracked: Vec<TrackedRoute>,
    /// Claims whose task is being read or whose restore is running.
    in_flight: Vec<TrackedRoute>,
    /// The preview bar's panel picker is open.
    menu_open: bool,
    /// The switch running now, by its request generation, and its panel.
    switching: Option<(u64, String)>,
    /// What the last switch came to: the preview it shows, or the refusal shown.
    last: Option<Result<String, String>>,
    /// The probe tests give the app in place of the live one.
    #[cfg(test)]
    probe: Option<PreviewHealthProbe>,
    /// The profile client tests give the app in place of the live one.
    #[cfg(test)]
    profile_client: Option<OrbitProfileClient>,
    /// Each restore's outcome, as `(panel id, task id, outcome)`.
    #[cfg(test)]
    restores: Vec<(String, i64, &'static str)>,
}

impl HostedPanelRoutes {
    fn track(&mut self, route: TrackedRoute) {
        if !self.tracked.contains(&route) {
            self.tracked.push(route);
        }
    }

    fn untrack(&mut self, route: &TrackedRoute) {
        self.tracked.retain(|tracked| tracked != route);
        self.in_flight.retain(|tracked| tracked != route);
    }

    fn settle(&mut self, route: &TrackedRoute) {
        self.in_flight.retain(|tracked| tracked != route);
    }
}

/// The profile a switch started against.
#[derive(Clone)]
struct SwitchContext {
    profile_id: i64,
    binding_generation: u64,
    client: OrbitProfileClient,
}

/// What the first fresh read and the probe settled.
#[derive(Clone)]
struct SwitchTarget {
    preview: TaskPreview,
    project_id: i64,
    observed_generation: u64,
}

/// One step of a running switch.
struct SwitchStep<'a> {
    owner: &'a PanelOwner,
    request: &'a PreviewRequest,
    panel_id: &'a str,
    generation: u64,
    context: &'a SwitchContext,
}

impl ConnApp {
    /// Records that `owner`'s thread opened task `offer.task_id`'s preview, so its preview bar
    /// offers the task's hosted panels. It switches nothing.
    pub(super) fn offer_task_preview(&mut self, owner: PanelOwner, offer: PreviewOffer) {
        if self
            .panel_routes
            .offers
            .get(&owner)
            .is_some_and(|shown| shown.task_id != offer.task_id)
        {
            self.panel_routes.menu_open = false;
            self.panel_routes.last = None;
        }
        self.panel_routes.offers.insert(owner, offer);
    }

    /// The offer `owner`'s preview bar shows, with the enabled hosted panels of its Project.
    pub(crate) fn task_preview_offer(
        &self,
        owner: &PanelOwner,
    ) -> Option<(PreviewOffer, Vec<HostedPanelRoute>)> {
        let offer = self.panel_routes.offers.get(owner)?.clone();
        let panels = self
            .orbit
            .profile_panel_section()
            .map(|section| section.hosted_panels(offer.project_id))
            .unwrap_or_default();
        Some((offer, panels))
    }

    /// Whether the preview bar's panel picker is open.
    pub(crate) fn panel_route_picker_open(&self) -> bool {
        self.panel_routes.menu_open
    }

    pub(crate) fn toggle_panel_route_picker(&mut self, cx: &mut Context<'_, Self>) {
        self.panel_routes.menu_open = !self.panel_routes.menu_open;
        cx.notify();
    }

    /// The panel a switch is checking now, and what the last switch came to.
    pub(crate) fn panel_switch_status(&self) -> (Option<&str>, Option<&Result<String, String>>) {
        (
            self.panel_routes
                .switching
                .as_ref()
                .map(|(_, panel)| panel.as_str()),
            self.panel_routes.last.as_ref(),
        )
    }

    /// Shows task `task_id`'s preview in hosted panel `panel_id`, for the thread whose panel is
    /// on screen. Only an explicit choice calls it; Browser tabs stay the default.
    pub(crate) fn switch_hosted_panel_preview(
        &mut self,
        task_id: i64,
        panel_id: String,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(owner) = self.thread_panels.owner().cloned() else {
            self.refuse_panel_switch(None, None, "This panel belongs to no thread.", cx);
            return;
        };
        self.switch_hosted_panel_preview_for(owner, task_id, panel_id, cx);
    }

    /// [`Self::switch_hosted_panel_preview`] for `owner`'s thread. The route changes only after
    /// a fresh authorized read, a healthy probe and a second fresh read that still agree, and
    /// only through the profile's compare-and-set. Any refusal is shown and changes no route.
    pub(crate) fn switch_hosted_panel_preview_for(
        &mut self,
        owner: PanelOwner,
        task_id: i64,
        panel_id: String,
        cx: &mut Context<'_, Self>,
    ) {
        let generation = self.task_previews.begin();
        self.panel_routes.menu_open = false;
        self.panel_routes.last = None;
        let shown = self
            .panel_routes
            .offers
            .get(&owner)
            .filter(|offer| offer.task_id == task_id)
            .map(|offer| offer.preview.clone());
        let request = match self.task_preview_request(&owner, task_id, shown) {
            Ok(request) => request,
            Err(error) => {
                self.refuse_panel_switch(Some(&owner), None, error, cx);
                return;
            }
        };
        let context = match self.panel_switch_context() {
            Ok(context) => context,
            Err(error) => {
                self.refuse_panel_switch(Some(&owner), None, &error, cx);
                return;
            }
        };
        let probe = self.preview_probe();
        self.panel_routes.switching = Some((generation, panel_id.clone()));
        cx.notify();
        let read = self.read_task_for_preview(task_id);
        cx.spawn(async move |this, cx| {
            let step = SwitchStep {
                owner: &owner,
                request: &request,
                panel_id: &panel_id,
                generation,
                context: &context,
            };
            let fresh = read.await;
            let Ok(Some(target)) =
                this.update(cx, |app, cx| app.prepare_panel_switch(&step, fresh, cx))
            else {
                return;
            };
            let url = target.preview.url.clone();
            let health = crate::live::RT
                .spawn(async move { probe.check(&url).await })
                .await
                .map_err(|error| error.to_string())
                .and_then(|health| health);
            let Ok(Some(reread)) =
                this.update(cx, |app, cx| app.probe_panel_switch(&step, health, cx))
            else {
                return;
            };
            let fresh = reread.await;
            let Ok(Some(claim)) = this.update(cx, |app, cx| {
                app.revalidate_panel_switch(&step, &target, fresh, cx)
            }) else {
                return;
            };
            let client = context.client.clone();
            let profile_id = context.profile_id;
            let claimed = crate::live::RT
                .spawn(async move { client.claim_panel_route(profile_id, &claim).await })
                .await
                .map_err(|error| ProfileError::Unreachable(error.to_string()))
                .and_then(|claimed| claimed);
            let _ = this.update(cx, |app, cx| {
                app.finish_panel_switch(&step, &target, claimed, cx);
            });
        })
        .detach();
    }

    fn panel_switch_context(&self) -> Result<SwitchContext, String> {
        let Some(profile_id) = self.orbit.active_profile_id() else {
            return Err("No Orbit profile is bound, so no hosted panel can switch.".to_owned());
        };
        Ok(SwitchContext {
            profile_id,
            binding_generation: self.orbit.binding_generation,
            client: self.panel_route_client()?,
        })
    }

    /// The same profile is still bound as when the switch started.
    fn same_binding(&self, context: &SwitchContext) -> bool {
        self.orbit.binding_generation == context.binding_generation
            && self.orbit.active_profile_id() == Some(context.profile_id)
    }

    /// The enabled hosted panel `panel_id` of Project `project_id` in the local profile.
    fn hosted_panel_route(&self, panel_id: &str, project_id: i64) -> Option<HostedPanelRoute> {
        self.orbit
            .profile_panel_section()?
            .hosted_panel(panel_id, project_id)
    }

    /// Checks the first fresh read: still the newest request, the same profile, the thread's
    /// own task and preview, and an eligible panel.
    fn prepare_panel_switch(
        &mut self,
        step: &SwitchStep<'_>,
        fresh: Result<TaskDetail, String>,
        cx: &mut Context<'_, Self>,
    ) -> Option<SwitchTarget> {
        let (preview, fresh) = self.authorize_panel_switch(step, step.request, fresh, cx)?;
        let project_id = fresh.summary.project.id;
        let Some(panel) = self.hosted_panel_route(step.panel_id, project_id) else {
            self.refuse_switch_step(
                step,
                "The panel is not an enabled web panel of this task's project.",
                cx,
            );
            return None;
        };
        Some(SwitchTarget {
            preview,
            project_id,
            observed_generation: panel.route_generation,
        })
    }

    /// After the probe: a healthy preview reads the task again.
    fn probe_panel_switch(
        &mut self,
        step: &SwitchStep<'_>,
        health: Result<PreviewHealth, String>,
        cx: &mut Context<'_, Self>,
    ) -> Option<impl std::future::Future<Output = Result<TaskDetail, String>> + use<>> {
        if !self.switch_is_current(step) {
            return None;
        }
        if let Err(error) = health {
            let error = format!("The panel was not switched: {error}.");
            self.refuse_switch_step(step, &error, cx);
            return None;
        }
        Some(self.read_task_for_preview(step.request.task_id))
    }

    /// Checks the second fresh read against the first, and the panel and profile again, after
    /// the probe's wait. Gives the claim to write.
    fn revalidate_panel_switch(
        &mut self,
        step: &SwitchStep<'_>,
        target: &SwitchTarget,
        fresh: Result<TaskDetail, String>,
        cx: &mut Context<'_, Self>,
    ) -> Option<PanelRouteClaimRequest> {
        // The preview the probe checked is the one the second read must still name.
        let request = PreviewRequest {
            shown: Some(target.preview.clone()),
            ..step.request.clone()
        };
        let (preview, fresh) = self.authorize_panel_switch(step, &request, fresh, cx)?;
        let unchanged = fresh.summary.project.id == target.project_id
            && self
                .hosted_panel_route(step.panel_id, target.project_id)
                .is_some_and(|panel| panel.route_generation == target.observed_generation);
        if !unchanged {
            self.refuse_switch_step(
                step,
                "The panel changed while its preview was checked. Nothing was switched.",
                cx,
            );
            return None;
        }
        Some(PanelRouteClaimRequest {
            panel_id: step.panel_id.to_owned(),
            project_id: target.project_id,
            task_id: step.request.task_id,
            preview_url: preview.url,
            observed_generation: Some(target.observed_generation),
        })
    }

    /// The checks both fresh reads go through.
    fn authorize_panel_switch(
        &mut self,
        step: &SwitchStep<'_>,
        request: &PreviewRequest,
        fresh: Result<TaskDetail, String>,
        cx: &mut Context<'_, Self>,
    ) -> Option<(TaskPreview, TaskDetail)> {
        if !self.switch_is_current(step) {
            return None;
        }
        if !self.same_binding(step.context) {
            self.refuse_switch_step(step, "The bound Orbit profile changed.", cx);
            return None;
        }
        // The thread may have gone, or another environment's thread taken its id, meanwhile.
        if let Err(error) = self.task_preview_request(step.owner, request.task_id, None) {
            self.refuse_switch_step(step, error, cx);
            return None;
        }
        let fresh = match fresh {
            Ok(fresh) => fresh,
            Err(error) => {
                let error = format!("Could not switch the panel: {error}");
                self.refuse_switch_step(step, &error, cx);
                return None;
            }
        };
        let preview = match authorize_preview(request, &fresh, |id| {
            self.names_owner_environment(id, step.owner)
        }) {
            Ok(preview) => preview,
            Err(refusal) => {
                let error = format!("Could not switch the panel: {refusal}");
                self.refuse_switch_step(step, &error, cx);
                return None;
            }
        };
        if fresh
            .interactive
            .phase
            .as_ref()
            .is_some_and(|phase| phase.is_finishing_or_ended())
        {
            self.refuse_switch_step(
                step,
                "The task is finishing, so its preview is not shown.",
                cx,
            );
            return None;
        }
        Some((preview, fresh))
    }

    fn finish_panel_switch(
        &mut self,
        step: &SwitchStep<'_>,
        target: &SwitchTarget,
        claimed: ProfileResult<PanelRouteClaim>,
        cx: &mut Context<'_, Self>,
    ) {
        let reason = match claimed {
            Ok(PanelRouteClaim::Claimed { settings, owner }) => {
                // A written claim is tracked even when a newer request came meanwhile: its route
                // must still come back when the task finishes.
                self.panel_routes.track(TrackedRoute {
                    profile_id: step.context.profile_id,
                    panel_id: step.panel_id.to_owned(),
                    owner,
                });
                if self
                    .orbit
                    .apply_saved_panel_edit(step.context.binding_generation, &settings)
                    .is_ok()
                {
                    self.reload_panel_addons(cx);
                    self.refresh_settings_orbit_info(cx);
                }
                if self.switch_is_current(step) {
                    self.panel_routes.switching = None;
                    self.panel_routes.last = Some(Ok(target.preview.url.clone()));
                }
                cx.notify();
                return;
            }
            Ok(PanelRouteClaim::Refused(reason)) => match reason {
                PanelRouteRefusal::MissingPanel => "The panel is no longer in the Orbit profile.",
                PanelRouteRefusal::Disabled => "The panel is disabled.",
                PanelRouteRefusal::NotEligible => {
                    "The panel is not an enabled web panel of this task's project."
                }
                PanelRouteRefusal::Superseded => {
                    "The panel's route changed meanwhile. Nothing was switched."
                }
            }
            .to_owned(),
            Err(ProfileError::VersionConflict) => {
                "The panel's route kept changing on another device, so it was left unchanged."
                    .to_owned()
            }
            Err(error) => format!("Could not switch the panel: {error}"),
        };
        if self.switch_is_current(step) {
            self.refuse_switch_step(step, &reason, cx);
        }
    }

    fn switch_is_current(&mut self, step: &SwitchStep<'_>) -> bool {
        if self.task_previews.is_current(step.generation) {
            return true;
        }
        if self
            .panel_routes
            .switching
            .as_ref()
            .is_some_and(|(generation, _)| *generation == step.generation)
        {
            self.panel_routes.switching = None;
        }
        false
    }

    fn refuse_switch_step(
        &mut self,
        step: &SwitchStep<'_>,
        error: &str,
        cx: &mut Context<'_, Self>,
    ) {
        self.refuse_panel_switch(Some(step.owner), Some(step.generation), error, cx);
    }

    /// Says why a hosted panel did not switch, in the preview bar and in `owner`'s chat when it is
    /// on screen.
    fn refuse_panel_switch(
        &mut self,
        owner: Option<&PanelOwner>,
        generation: Option<u64>,
        error: &str,
        cx: &mut Context<'_, Self>,
    ) {
        if generation.is_none_or(|generation| {
            self.panel_routes
                .switching
                .as_ref()
                .is_some_and(|(running, _)| *running == generation)
        }) {
            self.panel_routes.switching = None;
        }
        self.panel_routes.last = Some(Err(error.to_owned()));
        self.show_annotation_error(owner, error.to_owned(), cx);
        cx.notify();
    }

    /// Whether panel routes are written: with Orbit profile sync, or with a test's client.
    fn panel_routes_live(&self) -> bool {
        #[cfg(test)]
        if self.panel_routes.profile_client.is_some() {
            return true;
        }
        crate::orbit_sync::orbit_sync_enabled_by_env()
    }

    fn panel_route_client(&self) -> Result<OrbitProfileClient, String> {
        #[cfg(test)]
        if let Some(client) = &self.panel_routes.profile_client {
            return Ok(client.clone());
        }
        if conn_ui::in_test() || !crate::orbit_sync::orbit_sync_enabled_by_env() {
            return Err("Orbit profile sync is off, so no hosted panel can switch.".to_owned());
        }
        OrbitProfileClient::live()
            .map_err(|error| format!("The Orbit Gateway is unreachable: {error}"))
    }

    fn preview_probe(&self) -> PreviewHealthProbe {
        #[cfg(test)]
        if let Some(probe) = &self.panel_routes.probe {
            return probe.clone();
        }
        PreviewHealthProbe::live()
    }

    /// A task changed on Hub: claims of that task (or, for a list change, of every task) are
    /// reconciled.
    pub(crate) fn panel_routes_task_invalidated(
        &mut self,
        invalidation: &TasksInvalidation,
        cx: &mut Context<'_, Self>,
    ) {
        match invalidation {
            TasksInvalidation::Task(task_id) => self.reconcile_panel_routes(Some(*task_id), cx),
            TasksInvalidation::List => self.reconcile_panel_routes(None, cx),
        }
    }

    /// Restores each route whose task a fresh read shows finishing or ended. The claims are the
    /// ones this app tracks and the `routeOwner`s on the bound profile's rows, so claims made
    /// before a restart or on another device are reconciled too. A failed task read keeps the
    /// claim, as does a restore whose compare-and-set ran out of retries; a missing or disabled
    /// row, or a row no longer carrying the claim, drops it without writing.
    pub(crate) fn reconcile_panel_routes(&mut self, task: Option<i64>, cx: &mut Context<'_, Self>) {
        if !self.panel_routes_live() {
            return;
        }
        let Some(profile_id) = self.orbit.active_profile_id() else {
            return;
        };
        let Ok(client) = self.panel_route_client() else {
            return;
        };
        if let Some(section) = self.orbit.profile_panel_section() {
            for (panel_id, owner) in section.route_owners() {
                self.panel_routes.track(TrackedRoute {
                    profile_id,
                    panel_id,
                    owner,
                });
            }
        }
        let mut by_task: std::collections::BTreeMap<i64, Vec<TrackedRoute>> = Default::default();
        for route in &self.panel_routes.tracked {
            if route.profile_id == profile_id
                && task.is_none_or(|task| task == route.owner.task_id)
                && !self.panel_routes.in_flight.contains(route)
            {
                by_task
                    .entry(route.owner.task_id)
                    .or_default()
                    .push(route.clone());
            }
        }
        let binding_generation = self.orbit.binding_generation;
        for (task_id, routes) in by_task {
            self.panel_routes.in_flight.extend(routes.iter().cloned());
            let read = self.read_task_for_preview(task_id);
            let client = client.clone();
            cx.spawn(async move |this, cx| {
                let fresh = read.await;
                let Ok(restores) = this.update(cx, |app, cx| {
                    app.panel_routes_after_read(task_id, routes, fresh, cx)
                }) else {
                    return;
                };
                for route in restores {
                    let client = client.clone();
                    let target = route.clone();
                    let outcome = crate::live::RT
                        .spawn(async move {
                            client
                                .restore_panel_route(
                                    target.profile_id,
                                    &target.panel_id,
                                    &target.owner,
                                )
                                .await
                        })
                        .await
                        .map_err(|error| ProfileError::Unreachable(error.to_string()))
                        .and_then(|outcome| outcome);
                    if this
                        .update(cx, |app, cx| {
                            app.finish_panel_restore(&route, binding_generation, outcome, cx);
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            })
            .detach();
        }
    }

    /// The claims of task `task_id` to restore now: all of them when the fresh read shows the
    /// task finishing or ended, none otherwise. A read that failed or answered for another task
    /// is not a confirmed Finish or Cancel, and restores nothing.
    fn panel_routes_after_read(
        &mut self,
        task_id: i64,
        routes: Vec<TrackedRoute>,
        fresh: Result<TaskDetail, String>,
        cx: &mut Context<'_, Self>,
    ) -> Vec<TrackedRoute> {
        let finished = fresh.as_ref().is_ok_and(|fresh| {
            fresh.summary.id == task_id
                && fresh
                    .interactive
                    .phase
                    .as_ref()
                    .is_some_and(|phase| phase.is_finishing_or_ended())
        });
        if !finished {
            if let Err(error) = &fresh {
                log::info!("kept the panel routes of task {task_id}: {error}");
            }
            for route in &routes {
                self.panel_routes.settle(route);
            }
            return Vec::new();
        }
        // The task's preview is gone with it: its bars stop offering it.
        self.panel_routes
            .offers
            .retain(|_, offer| offer.task_id != task_id);
        cx.notify();
        routes
    }

    fn finish_panel_restore(
        &mut self,
        route: &TrackedRoute,
        binding_generation: u64,
        outcome: ProfileResult<PanelRouteRestore>,
        cx: &mut Context<'_, Self>,
    ) {
        let label = match outcome {
            Ok(PanelRouteRestore::Restored(settings)) => {
                self.panel_routes.untrack(route);
                if self
                    .orbit
                    .apply_saved_panel_edit(binding_generation, &settings)
                    .is_ok()
                {
                    self.reload_panel_addons(cx);
                    self.refresh_settings_orbit_info(cx);
                }
                "restored"
            }
            Ok(PanelRouteRestore::Dropped) => {
                self.panel_routes.untrack(route);
                "dropped"
            }
            Ok(PanelRouteRestore::NotOwner) => {
                self.panel_routes.untrack(route);
                "not-owner"
            }
            Err(error) => {
                // Kept: the next reconcile tries again.
                log::warn!(
                    "could not restore panel {}'s route yet: {error}",
                    route.panel_id
                );
                self.panel_routes.settle(route);
                "retry"
            }
        };
        #[cfg(test)]
        self.panel_routes
            .restores
            .push((route.panel_id.clone(), route.owner.task_id, label));
        #[cfg(not(test))]
        let _ = label;
        cx.notify();
    }

    /// Follows task invalidations from the shared Orbit follower, to reconcile panel routes.
    pub(super) fn pump_panel_route_invalidations(
        mut invalidations: tokio::sync::broadcast::Receiver<TasksInvalidation>,
        cx: &mut Context<'_, Self>,
    ) {
        cx.spawn(async move |this, cx| {
            loop {
                let recv = crate::live::RT
                    .spawn(async move {
                        let item = invalidations.recv().await;
                        (item, invalidations)
                    })
                    .await;
                let Ok((item, next)) = recv else {
                    break;
                };
                invalidations = next;
                let invalidation = match item {
                    Ok(invalidation) => invalidation,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        TasksInvalidation::List
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                if this
                    .update(cx, |app, cx| {
                        app.panel_routes_task_invalidated(&invalidation, cx)
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }
}

impl ConnApp {
    /// The preview bar over the right panel of a thread that opened an interactive task's
    /// preview: "Preview in <panel>" for the one enabled hosted panel of the task's Project, or a
    /// picker listing each one when several match. `None` when nothing is offered.
    pub(super) fn render_task_preview_bar(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> Option<gpui_kit::AnyElement> {
        use gpui_kit::prelude::*;
        use gpui_kit::{MouseButton, SharedString, div, px};

        use crate::a11y::ConnA11yExt as _;
        use crate::theme::hsla;

        let owner = self.thread_panels.owner()?;
        let (offer, panels) = self.task_preview_offer(owner)?;
        let (switching, last) = self.panel_switch_status();
        let error = last.and_then(|last| last.as_ref().err()).cloned();
        if panels.is_empty() && error.is_none() {
            return None;
        }
        let fg = hsla(self.tokens.foreground);
        let muted = hsla(self.tokens.muted_foreground);
        let hover = hsla(self.tokens.shell_highlight);
        let app = cx.entity();
        let button = |id: String, label: String, on_click: Box<dyn Fn(&mut gpui_kit::App)>| {
            div()
                .id(SharedString::from(id.clone()))
                .a11y_button(id, label.clone())
                .px(px(8.0))
                .h(px(24.0))
                .flex()
                .items_center()
                .rounded(px(6.0))
                .text_color(fg)
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    on_click(cx);
                })
                .child(label)
        };
        let switch = |panel: &HostedPanelRoute| {
            let app = app.clone();
            let panel_id = panel.panel_id.clone();
            let task_id = offer.task_id;
            button(
                format!("task-preview.panel.{}", panel.panel_id),
                format!("Preview in {}", panel.title),
                Box::new(move |cx| {
                    app.update(cx, |app, cx| {
                        app.switch_hosted_panel_preview(task_id, panel_id.clone(), cx);
                    });
                }),
            )
        };
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .text_color(muted)
                    .child(format!("Task #{} preview", offer.task_id)),
            );
        match panels.as_slice() {
            [] => {}
            [panel] => row = row.child(switch(panel)),
            several => {
                let toggle = {
                    let app = app.clone();
                    button(
                        "task-preview.panels".to_owned(),
                        "Preview in a panel…".to_owned(),
                        Box::new(move |cx| {
                            app.update(cx, |app, cx| app.toggle_panel_route_picker(cx));
                        }),
                    )
                };
                row = row.child(toggle);
                if self.panel_route_picker_open() {
                    row = row.children(several.iter().map(switch));
                }
            }
        }
        if let Some(panel) = switching {
            row = row.child(
                div()
                    .text_color(muted)
                    .child(format!("Checking the preview for {panel}…")),
            );
        }
        let mut bar = div()
            .id("task-preview-bar")
            .a11y_group("task-preview.bar", "Task preview")
            .flex()
            .flex_col()
            .gap(px(2.0))
            .px(px(10.0))
            .py(px(4.0))
            .text_size(px(13.0))
            .line_height(px(20.0))
            .child(row);
        if let Some(error) = error {
            bar = bar.child(
                div()
                    .id("task-preview-bar-error")
                    .a11y_group("task-preview.error", error.clone())
                    .text_color(hsla(self.tokens.destructive))
                    .child(error),
            );
        }
        Some(bar.into_any_element())
    }
}

#[cfg(test)]
impl ConnApp {
    /// The synced web panels the app's catalogue was built from.
    pub(crate) fn orbit_profile_panels_for_test(
        &self,
    ) -> Vec<conn_desktop::orbit::OrbitPanelDescriptor> {
        self.orbit.profile_panels.clone()
    }

    /// The owner of the panel on screen.
    pub(crate) fn shown_panel_owner_for_test(&self) -> Option<PanelOwner> {
        self.thread_panels.owner().cloned()
    }

    /// A profile read finished with `result`, as a start, a reconnect or a profile change ends.
    pub(crate) fn finish_orbit_fetch_for_test(
        &mut self,
        result: crate::orbit_sync::OrbitFetchResult,
        cx: &mut Context<'_, Self>,
    ) {
        self.finish_orbit_fetch(Ok(result), false, cx);
    }

    /// Writes panel routes through `client` instead of the live Gateway.
    pub(crate) fn set_panel_route_client_for_test(&mut self, client: OrbitProfileClient) {
        self.panel_routes.profile_client = Some(client);
    }

    /// Checks previews with `probe` instead of the network.
    pub(crate) fn set_preview_probe_for_test(&mut self, probe: PreviewHealthProbe) {
        self.panel_routes.probe = Some(probe);
    }

    /// What the last switch came to.
    pub(crate) fn last_panel_switch_for_test(&self) -> Option<Result<String, String>> {
        self.panel_routes.last.clone()
    }

    /// The claims tracked, as `(panel id, task id)`.
    pub(crate) fn tracked_panel_routes_for_test(&self) -> Vec<(String, i64)> {
        self.panel_routes
            .tracked
            .iter()
            .map(|route| (route.panel_id.clone(), route.owner.task_id))
            .collect()
    }

    /// No switch, task read or restore is running.
    pub(crate) fn panel_routes_idle_for_test(&self) -> bool {
        self.panel_routes.switching.is_none() && self.panel_routes.in_flight.is_empty()
    }

    /// Each restore's outcome so far, as `(panel id, task id, outcome)`.
    pub(crate) fn panel_restores_for_test(&self) -> Vec<(String, i64, &'static str)> {
        self.panel_routes.restores.clone()
    }

    /// Offers task `task_id`'s preview in `owner`'s bar, as an authorized open would.
    pub(crate) fn offer_task_preview_for_test(
        &mut self,
        owner: PanelOwner,
        task_id: i64,
        project_id: i64,
        preview: TaskPreview,
    ) {
        self.offer_task_preview(
            owner,
            PreviewOffer {
                task_id,
                project_id,
                preview,
            },
        );
    }

    /// The task preview `owner`'s bar offers, with the titles of the panels it lists.
    pub(crate) fn task_preview_offer_for_test(
        &self,
        owner: &PanelOwner,
    ) -> Option<(i64, Vec<String>)> {
        self.task_preview_offer(owner).map(|(offer, panels)| {
            (
                offer.task_id,
                panels.into_iter().map(|panel| panel.panel_id).collect(),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// A network that answers the page with `status` and `body` and the WebSocket with
    /// `upgrade`, recording each WebSocket it was asked to open.
    pub(crate) struct FakeNetwork {
        status: u16,
        body: &'static str,
        upgrade: Result<(), &'static str>,
        hang: bool,
        upgrades: Mutex<Vec<String>>,
    }

    impl FakeNetwork {
        fn new(status: u16, body: &'static str, upgrade: Result<(), &'static str>) -> Arc<Self> {
            Arc::new(Self {
                status,
                body,
                upgrade,
                hang: false,
                upgrades: Mutex::default(),
            })
        }
    }

    impl PreviewProbeTransport for FakeNetwork {
        fn get(&self, _url: &str) -> BoxFuture<'static, Result<ProbeResponse, String>> {
            let response = ProbeResponse {
                status: self.status,
                body: self.body.to_owned(),
            };
            let hang = self.hang;
            Box::pin(async move {
                if hang {
                    futures::future::pending::<()>().await;
                }
                Ok(response)
            })
        }

        fn upgrade(&self, url: &str) -> BoxFuture<'static, Result<(), String>> {
            self.upgrades.lock().expect("upgrades").push(url.to_owned());
            let upgrade = self.upgrade.map_err(str::to_owned);
            Box::pin(async move { upgrade })
        }
    }

    fn check(network: &Arc<FakeNetwork>, url: &str) -> Result<PreviewHealth, String> {
        let probe = PreviewHealthProbe::new(network.clone(), Duration::from_millis(50));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        runtime.block_on(probe.check(url))
    }

    const VITE_PAGE: &str = r#"<script type="module" src="/__orbit/vite/@vite/client"></script>"#;

    #[test]
    fn panel_route_probe_checks_vite_hmr_only_for_vite_pages() {
        let vite = FakeNetwork::new(200, VITE_PAGE, Ok(()));
        assert_eq!(
            check(&vite, "https://task-738.orbit.test/app"),
            Ok(PreviewHealth::HttpAndHmr)
        );
        assert_eq!(
            *vite.upgrades.lock().unwrap(),
            ["wss://task-738.orbit.test/__orbit/vite/"]
        );

        let plain = FakeNetwork::new(302, "<html>Laravel</html>", Err("never asked"));
        assert_eq!(
            check(&plain, "https://task-738.orbit.test:8443/"),
            Ok(PreviewHealth::Http)
        );
        assert!(
            plain.upgrades.lock().unwrap().is_empty(),
            "no WebSocket for a plain page"
        );

        let broken_hmr = FakeNetwork::new(200, "<script src=\"/@vite/client\">", Err("refused"));
        let error = check(&broken_hmr, "https://task-738.orbit.test:8443/").unwrap_err();
        assert!(error.contains("live reload"), "{error}");
        assert_eq!(
            *broken_hmr.upgrades.lock().unwrap(),
            ["wss://task-738.orbit.test:8443/__orbit/vite/"]
        );
    }

    #[test]
    fn panel_route_probe_refuses_errors_and_hangs() {
        for status in [404, 500, 502, 101] {
            let network = FakeNetwork::new(status, VITE_PAGE, Ok(()));
            let error = check(&network, "https://task-738.orbit.test/").unwrap_err();
            assert!(error.contains(&status.to_string()), "{error}");
            assert!(network.upgrades.lock().unwrap().is_empty());
        }
        let hanging = Arc::new(FakeNetwork {
            hang: true,
            ..Arc::into_inner(FakeNetwork::new(200, "", Ok(()))).unwrap()
        });
        let error = check(&hanging, "https://task-738.orbit.test/").unwrap_err();
        assert!(error.contains("in time"), "{error}");
    }

    #[test]
    fn panel_route_hmr_url_matches_the_managed_preview_path() {
        assert_eq!(
            hmr_url("https://task-1.orbit.test/a/b?c=1").as_deref(),
            Some("wss://task-1.orbit.test/__orbit/vite/")
        );
        assert_eq!(hmr_url("http://localhost:5173/"), None);
        assert!(references_vite("import '/@vite/client'"));
        assert!(!references_vite("<html>vite</html>"));
    }
}
