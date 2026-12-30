//! Agent panel requests: `panel_open` and the file, preview, database and MCP calls agents make.

use conn_state::{PanelOwner, PanelSurface};
use gpui_kit::{Context, Window};

use super::{ConnMacApp, PanelOrigin, PanelReply, agent_panel_tab};

impl ConnMacApp {
    /// Dispatches one agent panel request received on `conn-client`'s auto-resubscribed
    /// `panels.requests` stream (`panel_open`, `database_query`, `mcp_connect`, `mcp_call`) and
    /// replies via `panels.respond`.
    ///
    /// `origin` is the connection the request came from. It reaches only the panel whose owner
    /// is that environment's `request.thread_id`, resolved when the request is handled: a
    /// thread id another environment also holds is a different thread.
    pub(crate) fn dispatch_agent_panel_request(
        &self,
        request: conn_contract::source::DesktopPanelRequest,
        origin: PanelOrigin,
        reply: PanelReply,
        cx: &mut Context<'_, Self>,
    ) {
        const NOT_ON_THREAD: &str = "The user is looking at another thread, so Conn did not run this. Ask them to open your thread, then try again.";

        let device_name = self.device_name();
        // Counted until it replies, so an update click waits for it. While an update hands over
        // admission drains: the call is refused, and its refusal still counts until it is sent.
        let admitted = crate::handover::try_admit_agent_call();
        let draining = admitted.is_none();
        let call = admitted.unwrap_or_default();
        cx.spawn(async move |this, cx| {
            let _call = call;
            let thread = request.panel.thread_id.clone();
            let owner = if draining {
                Err(conn_panel_browser::agent_calls::DRAINING_MESSAGE.to_owned())
            } else {
                this.read_with(cx, |app, _| app.request_owner(&origin, &thread))
                    .map_err(|_| "Conn window closed.".to_owned())
                    .and_then(|owner| owner)
            };
            let owner = match owner {
                Ok(owner) => owner,
                Err(error) => {
                    let response = conn_contract::source::DesktopPanelResponse {
                        panel: conn_contract::AgentPanelResponse {
                            request_id: request.panel.request_id,
                            ok: false,
                            device_name: Some(device_name),
                            error: Some(error),
                            database: None,
                            mcp: None,
                            mcp_call: None,
                            addon_result: None,
                            devices_status: None,
                        },
                        selection: None,
                    };
                    reply.send(response).await;
                    return;
                }
            };
            let response = if let Some(action) = request.files_action {
                Self::handle_files_action(this, request.panel, owner, action, device_name, cx).await
            } else {
                let panel = Self::handle_agent_panel_request(
                    this,
                    request.panel,
                    owner,
                    device_name,
                    NOT_ON_THREAD,
                    cx,
                )
                .await;
                conn_contract::source::DesktopPanelResponse {
                    panel,
                    selection: None,
                }
            };
            reply.send(response).await;
        })
        .detach();
    }

    pub(super) async fn handle_files_action(
        this: gpui_kit::WeakEntity<Self>,
        request: conn_contract::AgentPanelRequest,
        owner: PanelOwner,
        action: conn_contract::source::FilesAction,
        device: String,
        cx: &mut gpui_kit::AsyncApp,
    ) -> conn_contract::source::DesktopPanelResponse {
        use conn_contract::source::FilesAction;
        let mut selection = None;
        let result = async {
            let valid = |app: &Self| app.thread_panels.owner() == Some(&owner);
            match action {
                FilesAction::Selection => {
                    selection = this
                        .read_with(cx, |app, cx| {
                            if !valid(app) {
                                return Err("The active thread changed.".to_owned());
                            }
                            let selected = app
                                .right_panel_surface_visible()
                                .then(|| app.right_panel.read(cx).selected_source(cx))
                                .flatten();
                            if selected
                                .as_ref()
                                .is_some_and(|source| source.text.len() > 64 * 1024)
                            {
                                return Err("Select a passage smaller than 64 KiB.".to_owned());
                            }
                            Ok(selected)
                        })
                        .map_err(|e| e.to_string())??;
                }
                FilesAction::Reveal {
                    path,
                    lines,
                    excerpt,
                } => {
                    let result = this
                        .update(cx, |app, cx| {
                            if !valid(app) {
                                return Err("The active thread changed.".to_owned());
                            }
                            if !conn_contract::source::workspace_relative(&path) {
                                return Err("Expected a workspace-relative path.".to_owned());
                            }
                            let surface = PanelSurface::File(path.clone());
                            app.select_right_panel_surface(surface.clone(), cx);
                            app.note_file_line(&surface, lines, cx);
                            if !app.right_panel_surface_visible() {
                                return Err(
                                    "Close the overlay to reveal source in Files.".to_owned()
                                );
                            }
                            Ok(app.right_panel.update(cx, |panel, cx| {
                                panel.reveal_lines(path, lines, Some(excerpt), cx)
                            }))
                        })
                        .map_err(|e| e.to_string())??;
                    result.await.map_err(|_| {
                        "The file or window changed before Conn could reveal the range.".to_string()
                    })??;
                }
            }
            Ok::<(), String>(())
        }
        .await;
        conn_contract::source::DesktopPanelResponse {
            panel: conn_contract::AgentPanelResponse {
                request_id: request.request_id,
                ok: result.is_ok(),
                device_name: Some(device),
                error: result.err(),
                database: None,
                mcp: None,
                mcp_call: None,
                addon_result: None,
                devices_status: None,
            },
            selection,
        }
    }

    pub(super) async fn handle_agent_panel_request(
        this: gpui_kit::WeakEntity<Self>,
        request: conn_contract::AgentPanelRequest,
        owner: PanelOwner,
        device_name: String,
        not_on_thread: &str,
        cx: &mut gpui_kit::AsyncApp,
    ) -> conn_contract::AgentPanelResponse {
        use conn_contract::{AgentPanelKind, AgentPanelResponse};

        let mut resp = AgentPanelResponse {
            request_id: request.request_id.clone(),
            ok: true,
            device_name: Some(device_name),
            error: None,
            database: None,
            mcp: None,
            mcp_call: None,
            addon_result: None,
            devices_status: None,
        };

        // `panel_list_tools` inspects installed add-ons live without focusing the window or
        // opening any tab, overlaying live WebMCP tools for already-mounted panels. When
        // `panelId` targets an unmounted `webmcp: true` panel, lazily boots it hidden once to
        // discover its dynamic tools.
        if request.panel == AgentPanelKind::Addon
            && request.addon_action.as_deref() == Some("list_tools")
        {
            let filter_id = request.addon_id.clone();
            let window_handle = this
                .read_with(cx, |app, _| app.preview_window)
                .ok()
                .flatten();
            let boot_wait = if let (Some(addon_id), Some(window_handle)) =
                (filter_id.as_deref(), window_handle)
            {
                window_handle
                    .update(cx, |_, window, cx| {
                        this.update(cx, |app, cx| {
                            let addons = app.reload_panel_addons(cx);
                            let live = app.right_panel.read(cx).live_addon_tools(Some(&owner), cx);
                            let resolved =
                                crate::panels::addons::resolve_addon_id(addon_id, &addons)
                                    .to_owned();
                            let addon = crate::panels::addons::find_addon(&resolved, &addons)?;
                            if !addon.manifest.webmcp || live.contains_key(&resolved) {
                                return None;
                            }
                            let target = app.owner_panel_target(&owner, &resolved).ok()?;
                            if addon.manifest.needs_project && !target.has_project {
                                return None;
                            }
                            let tab = conn_state::RightPanelTab::Addon(resolved);
                            app.right_panel.update(cx, |panel, cx| {
                                let host = panel
                                    .ensure_owner_web_panel(
                                        &owner,
                                        &tab,
                                        target.context,
                                        window,
                                        cx,
                                    )
                                    .ok()?;
                                Some(host.update(cx, |host, cx| {
                                    host.make_page_for_agent(cx);
                                    host.wait_for_tools(
                                        crate::panels::web_panel::WEBMCP_LIST_WAIT_TIMEOUT,
                                        cx,
                                    )
                                }))
                            })
                        })
                    })
                    .ok()
                    .and_then(|res| res.ok())
                    .flatten()
            } else {
                None
            };
            if let Some(rx) = boot_wait {
                let _ = rx.await;
            }
            let catalog = this.update(cx, |app, cx| {
                let addons = app.reload_panel_addons(cx);
                let live_tools = app.right_panel.read(cx).live_addon_tools(Some(&owner), cx);
                let panels = crate::panels::addons::build_tool_catalog_with_live(
                    &addons,
                    filter_id.as_deref(),
                    &live_tools,
                );
                let version = app
                    .orbit
                    .snapshot
                    .panels_meta
                    .as_ref()
                    .map(|meta| meta.version);
                serde_json::json!({ "panels": panels, "panelsVersion": version })
            });
            match catalog {
                Ok(value) => resp.addon_result = Some(value),
                Err(_) => {
                    resp.ok = false;
                    resp.error = Some("Conn window closed.".to_owned());
                }
            }
            return resp;
        }

        // `panel_set_route` switches (or resets) the active route URL for an external add-on
        // panel immediately and syncs `previewUrl` back to the Orbit profile when applicable.
        if request.panel == AgentPanelKind::Addon
            && request.addon_action.as_deref() == Some("set_route")
        {
            let Some(addon_id) = request
                .addon_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            else {
                resp.ok = false;
                resp.error = Some("Missing addonId for set_route request.".to_owned());
                return resp;
            };
            let next_url = request
                .addon_args
                .as_ref()
                .and_then(|v| v.get("url"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let focus_window = request.focus_window;
            let task = this.update(cx, |app, cx| app.set_panel_route(&addon_id, next_url, cx));
            let result = match task {
                Ok(task) => task.await,
                Err(_) => Err("Conn window closed.".to_owned()),
            };
            match result {
                Ok(value) => {
                    if focus_window {
                        let _ = this.update(cx, |app, cx| {
                            if app.thread_panels.owner() == Some(&owner) {
                                let id = crate::panels::addons::resolve_addon_id(
                                    &addon_id,
                                    &app.panel_addons,
                                )
                                .to_owned();
                                app.select_right_panel_tab(
                                    conn_state::RightPanelTab::Addon(id),
                                    cx,
                                );
                            }
                        });
                    }
                    resp.addon_result = Some(value);
                }
                Err(err) => {
                    resp.ok = false;
                    resp.error = Some(err);
                }
            }
            return resp;
        }

        // The shown panel is this environment's thread, not one with the same id elsewhere.
        let Some((on_thread, window_handle)) = this
            .read_with(cx, |app, _| {
                (
                    app.thread_panels.owner() == Some(&owner),
                    app.preview_window,
                )
            })
            .ok()
        else {
            resp.ok = false;
            resp.error = Some("Conn window closed.".to_owned());
            return resp;
        };

        if request.panel == AgentPanelKind::Addon && request.addon_action.is_some() {
            return Self::handle_addon_panel_request(this, request, owner, window_handle, resp, cx)
                .await;
        }
        if request.panel == AgentPanelKind::Mcp
            && (request.mcp_server.is_some() || request.mcp_call.is_some())
        {
            #[cfg(feature = "panel-mcp")]
            {
                let _ = this.update(cx, |app, cx| app.ensure_mcp_addon_loaded(cx));
                return Self::handle_mcp_via_addon(this, request, owner, window_handle, resp, cx)
                    .await;
            }
            #[cfg(not(feature = "panel-mcp"))]
            {
                resp.ok = false;
                resp.error = Some("The MCP panel is not enabled in this build.".to_owned());
                return resp;
            }
        }

        if request.panel == AgentPanelKind::Devices {
            let status =
                Self::show_devices(this, request, owner, window_handle, not_on_thread, cx).await;
            match status {
                Ok(status) => resp.devices_status = Some(status),
                Err(error) => {
                    resp.ok = false;
                    resp.error = Some(error);
                }
            }
            return resp;
        }

        if !on_thread {
            let Some(window_handle) = window_handle else {
                resp.ok = false;
                resp.error = Some("Conn window closed.".to_owned());
                return resp;
            };
            let result = window_handle.update(cx, |_, window, cx| {
                this.update(cx, |app, cx| {
                    app.prepare_background_panel(&owner, &request, not_on_thread, window, cx)
                })
            });
            if let Ok(Ok(Some(error))) = result {
                resp.ok = false;
                resp.error = Some(error);
            }
            return resp;
        }

        // A thread without a project opens Tasks in place of an add-on that needs one.
        let redirected = this
            .update(cx, |app, cx| {
                let target_tab = agent_panel_tab(
                    request.panel,
                    request.addon_id.as_deref(),
                    &app.panel_addons,
                );
                let redirected = target_tab != app.tab_for_shown_thread(target_tab.clone());
                app.select_right_panel_tab(target_tab, cx);
                redirected
            })
            .unwrap_or(false);
        if redirected {
            return resp;
        }

        let action = match request.panel {
            AgentPanelKind::Database => request.sql.map(|sql| {
                if request.run == Some(true) {
                    crate::panels::AgentPanelAction::DatabaseQuery {
                        sql,
                        connection: request.connection,
                    }
                } else {
                    crate::panels::AgentPanelAction::DatabaseQueueSql {
                        owner: owner.clone(),
                        sql,
                    }
                }
            }),
            // A named tab is one of this thread's desktop tabs (the server checked it is hosted):
            // show that one instead of the tab the Browser panel showed last.
            AgentPanelKind::Browser => {
                let mut chosen_tab = None;
                if let Some(record) = request.tab_id {
                    match this.update(cx, |app, cx| {
                        app.show_agent_browser_tab(&owner.environment, &record, cx)
                    }) {
                        Ok(Ok(id)) => chosen_tab = Some(id),
                        Ok(Err(error)) => {
                            resp.ok = false;
                            resp.error = Some(error);
                        }
                        Err(_) => {}
                    }
                }
                if resp.ok && crate::panels::declarative_browser_enabled() {
                    Some(crate::panels::AgentPanelAction::OpenDeclarativeBrowser {
                        tab_id: chosen_tab,
                    })
                } else {
                    None
                }
            }
            AgentPanelKind::Diff
            | AgentPanelKind::Files
            | AgentPanelKind::Mcp
            | AgentPanelKind::Terminal
            | AgentPanelKind::Devices
            | AgentPanelKind::Addon => None,
        };

        if let Some(action) = action {
            let Some(window_handle) = window_handle else {
                resp.ok = false;
                resp.error = Some("Conn window closed.".to_owned());
                return resp;
            };
            let dispatched = window_handle.update(cx, |_, window, cx| {
                this.update(cx, |app, cx| {
                    app.right_panel.update(cx, |panel, cx| {
                        panel.dispatch_agent_action(action, window, cx)
                    })
                })
            });
            match dispatched {
                Ok(Ok(crate::panels::AgentPanelDispatch::Immediate(Ok(())))) => {}
                Ok(Ok(crate::panels::AgentPanelDispatch::Immediate(Err(refused)))) => {
                    resp.ok = false;
                    resp.error = Some(refused);
                }
                Ok(Ok(crate::panels::AgentPanelDispatch::Database(rx))) => match rx.await {
                    Ok(Ok(db_res)) => resp.database = Some(db_res),
                    Ok(Err(err)) => {
                        resp.ok = false;
                        resp.error = Some(err);
                    }
                    Err(_) => {
                        resp.ok = false;
                        resp.error = Some("Database query cancelled.".to_owned());
                    }
                },
                _ => {
                    resp.ok = false;
                    resp.error = Some("Conn window closed.".to_owned());
                }
            }
        }

        resp
    }

    /// `panel_open` for Devices, alone or with a Mac to connect to. The error is why no screen came.
    async fn show_devices(
        this: gpui_kit::WeakEntity<Self>,
        request: conn_contract::AgentPanelRequest,
        owner: PanelOwner,
        window_handle: Option<gpui_kit::AnyWindowHandle>,
        not_on_thread: &str,
        cx: &mut gpui_kit::AsyncApp,
    ) -> Result<conn_contract::AgentPanelDevicesStatus, String> {
        use conn_contract::AgentPanelDevicesStatus as Status;
        use conn_panel_device::HostScreen;
        let closed = || "Conn window closed.".to_owned();
        let window_handle = window_handle.ok_or_else(closed)?;
        let row = window_handle
            .update(cx, |_, window, cx| {
                this.update(cx, |app, cx| {
                    app.open_devices(&owner, &request, not_on_thread, window, cx)
                })
            })
            .and_then(|opened| opened)
            .map_err(|_| closed())??;
        let Some((node, row)) = row else {
            return Ok(Status::Opening);
        };
        row.await?;
        let screen = window_handle
            .update(cx, |_, window, cx| {
                this.update(cx, |app, cx| {
                    app.show_host_screen(&owner, &node, not_on_thread, window, cx)
                })
            })
            .and_then(|shown| shown)
            .map_err(|_| closed())??;
        match screen.await {
            HostScreen::Connecting => Ok(Status::Connecting),
            HostScreen::Live => Ok(Status::Live),
            HostScreen::Failed(why) => Err(why),
        }
    }

    /// Opens Devices in `owner`'s panel, or starts looking for the Mac the request names. The panel stays as it is until
    /// that Mac is ready: showing Devices would reconnect the screen the thread had open before. A thread the user is
    /// not looking at gets the tab alone, as a screen there would show nobody a frame.
    #[expect(
        clippy::type_complexity,
        reason = "the node and its row's wait, for the one caller above"
    )]
    fn open_devices(
        &mut self,
        owner: &PanelOwner,
        request: &conn_contract::AgentPanelRequest,
        not_on_thread: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<Option<(String, gpui_kit::Task<Result<(), String>>)>, String> {
        use conn_contract::AgentPanelTarget;
        let on_thread = self.thread_panels.owner() == Some(owner);
        let node = match &request.target {
            None if on_thread => {
                self.select_right_panel_tab(conn_state::RightPanelTab::Device, cx);
                return Ok(None);
            }
            None => {
                let refused =
                    self.prepare_background_panel(owner, request, not_on_thread, window, cx);
                return refused.map_or(Ok(None), Err);
            }
            Some(_) if !on_thread => return Err(not_on_thread.to_owned()),
            Some(AgentPanelTarget::ThreadHost(_)) => self.thread_host_node(&owner.environment)?,
            Some(AgentPanelTarget::Node(node)) => node.name.clone(),
        };
        // A hidden panel may not have what the app knows by now.
        self.sync_device_fleet(cx);
        let device = self
            .right_panel
            .update(cx, |panel, cx| panel.ensure_device(window, cx));
        let row = device.update(cx, |device, cx| device.await_host_row(&node, cx));
        Ok(Some((node, row)))
    }

    /// Shows the screen of `node`, whose row is ready, in `owner`'s thread. It is selected before Devices shows, so what
    /// the thread had open neither shows nor connects.
    fn show_host_screen(
        &mut self,
        owner: &PanelOwner,
        node: &str,
        not_on_thread: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<gpui_kit::Task<conn_panel_device::HostScreen>, String> {
        if self.thread_panels.owner() != Some(owner) {
            return Err(not_on_thread.to_owned());
        }
        let device = self
            .right_panel
            .update(cx, |panel, cx| panel.ensure_device(window, cx));
        device.update(cx, |device, cx| device.select_host_screen(owner, node, cx))?;
        self.select_right_panel_tab(conn_state::RightPanelTab::Device, cx);
        Ok(device.update(cx, |device, cx| device.await_host_screen(owner, node, cx)))
    }

    async fn handle_addon_panel_request(
        this: gpui_kit::WeakEntity<Self>,
        request: conn_contract::AgentPanelRequest,
        owner: PanelOwner,
        window_handle: Option<gpui_kit::AnyWindowHandle>,
        mut resp: conn_contract::AgentPanelResponse,
        cx: &mut gpui_kit::AsyncApp,
    ) -> conn_contract::AgentPanelResponse {
        if request.addon_action.as_deref() != Some("call_tool") {
            resp.ok = false;
            resp.error = Some(
                "Unsupported or missing addonAction (expected \"list_tools\" or \"call_tool\")."
                    .to_owned(),
            );
            return resp;
        }
        let Some(addon_id) = request
            .addon_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            resp.ok = false;
            resp.error = Some("Missing addonId for call_tool request.".to_owned());
            return resp;
        };
        let Some(tool_name) = request
            .addon_tool
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            resp.ok = false;
            resp.error = Some("Missing addonTool for call_tool request.".to_owned());
            return resp;
        };
        let tool_args = request.addon_args.unwrap_or_else(|| serde_json::json!({}));

        let Some(window_handle) = window_handle else {
            resp.ok = false;
            resp.error = Some("Conn window closed.".into());
            return resp;
        };
        let started = window_handle.update(cx, |_, window, cx| {
            this.update(cx, |app, cx| {
                app.start_addon_tool_call(&owner, &addon_id, &tool_name, tool_args, window, cx)
            })
        });
        let result = match started {
            Ok(Ok(Ok(rx))) => rx
                .await
                .unwrap_or_else(|_| Err("Panel tool call cancelled.".into())),
            Ok(Ok(Err(e))) => Err(e),
            _ => Err("Conn window closed.".into()),
        };
        match result {
            Ok(value) => resp.addon_result = Some(value),
            Err(error) => {
                resp.ok = false;
                resp.error = Some(error);
            }
        }
        resp
    }

    pub(crate) fn start_addon_tool_call(
        &mut self,
        owner: &PanelOwner,
        addon_id: &str,
        tool_name: &str,
        tool_args: serde_json::Value,
        window: &mut gpui_kit::Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        let id = crate::panels::addons::resolve_addon_id(addon_id, &self.panel_addons);
        let moves = id == crate::panels::addons::PULL_REQUEST_ADDON_ID;
        let args = moves.then(|| tool_args.clone());
        let call = self.run_addon_tool(owner, addon_id, tool_name, tool_args, window, cx)?;
        let Some(args) = args else {
            return Ok(call);
        };
        // Where the Pull requests page went is known once the call succeeded.
        let (owner, tool) = (owner.clone(), tool_name.to_owned());
        let profile = self.tab_sync.profile;
        let (tx, rx) = tokio::sync::oneshot::channel();
        cx.spawn(async move |this, cx| {
            let outcome = call
                .await
                .unwrap_or_else(|_| Err("Panel tool call cancelled.".into()));
            if let Ok(answer) = &outcome
                && let Some(shown) = pull_request_shown_by(&tool, &args, answer)
            {
                let _ = this.update(cx, |app, cx| {
                    // Another profile's page went there, if it was bound meanwhile.
                    if app.tab_sync.profile == profile {
                        app.note_pull_request(&owner, shown, cx);
                    }
                });
            }
            let _ = tx.send(outcome);
        })
        .detach();
        Ok(rx)
    }

    fn run_addon_tool(
        &mut self,
        owner: &PanelOwner,
        addon_id: &str,
        tool_name: &str,
        tool_args: serde_json::Value,
        window: &mut gpui_kit::Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        let target = self.owner_panel_target(owner, addon_id)?;
        let tab =
            self.validate_addon_for_tool(owner, addon_id, tool_name, target.has_project, cx)?;
        let canonical_id = tab.addon_id().unwrap_or(addon_id);
        let shown = self.thread_panels.owner() == Some(owner);
        #[cfg(feature = "panel-mcp")]
        if !shown && canonical_id == crate::panels::addons::MCP_ADDON_ID {
            use crate::panels::addons::{McpAddonRoute, current_mcp_addon_route};
            match current_mcp_addon_route(&self.panel_addons) {
                McpAddonRoute::Ready(_) => {}
                McpAddonRoute::Ineligible(error) => return Err(error),
                McpAddonRoute::Absent => {
                    return Err(format!(
                        "Add-on panel '{}' is not installed.",
                        crate::panels::addons::MCP_ADDON_ID
                    ));
                }
            }
        }
        let mut pr_in_flight: Option<tokio::sync::watch::Receiver<bool>> = None;
        let mut pr_prerequisite: Option<(&'static str, serde_json::Value)> = None;
        if shown {
            let display_tab = if canonical_id == crate::panels::addons::PULL_REQUEST_ADDON_ID {
                let active_is_inbox =
                    self.right_panel_surface().kind() == conn_state::RightPanelTab::PullRequests;
                let (tab, in_flight, prereq) = self.right_panel.update(cx, |panel, _| {
                    panel.plan_pr_agent_tool(tool_name, active_is_inbox)
                });
                pr_in_flight = in_flight;
                pr_prerequisite = prereq;
                tab
            } else {
                tab.clone()
            };
            self.select_right_panel_tab(display_tab, cx);
        }
        let is_pr_transition_tool = shown
            && canonical_id == crate::panels::addons::PULL_REQUEST_ADDON_ID
            && matches!(
                tool_name,
                "open_inbox" | "open_detail" | "open_pull_request" | "switch_tab"
            );
        self.right_panel.update(cx, |panel, cx| {
            let host = panel.ensure_owner_web_panel(owner, &tab, target.context, window, cx)?;
            host.update(cx, |host, cx| host.make_page_for_agent(cx));
            #[cfg(feature = "panel-mcp")]
            if canonical_id == crate::panels::addons::MCP_ADDON_ID
                && matches!(
                    crate::panels::addons::current_mcp_addon_route(&self.panel_addons),
                    crate::panels::addons::McpAddonRoute::Ready(_)
                )
                && let Err(error) = conn_mcp_client::disk::verify_store_readable()
            {
                host.update(cx, |host, cx| {
                    host.report_tool_error(tool_name, crate::panels::MCP_PREPARATION_FAILURE, cx);
                });
                return Err(error);
            }
            use crate::panels::web_panel::{TOOL_CALL_TIMEOUT, ToolCallContextScope};
            let scope = if shown {
                ToolCallContextScope::Any
            } else {
                ToolCallContextScope::Bound
            };
            if pr_in_flight.is_some() || pr_prerequisite.is_some() {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let transition_done_tx = if is_pr_transition_tool || pr_prerequisite.is_some() {
                    let (done_tx, done_rx) = tokio::sync::watch::channel(false);
                    panel.track_pr_transition(done_rx);
                    Some(done_tx)
                } else {
                    None
                };
                let follow_host = host.downgrade();
                let follow_tool = tool_name.to_owned();
                let owner_for_revert = owner.clone();
                let initial_prereq = if pr_in_flight.is_none() {
                    pr_prerequisite.take().map(|(prereq_tool, prereq_args)| {
                        let prereq_rx = host.update(cx, |host, cx| {
                            host.invoke_tool_with(
                                prereq_tool,
                                prereq_args,
                                TOOL_CALL_TIMEOUT,
                                scope,
                                cx,
                            )
                        });
                        (prereq_tool, prereq_rx)
                    })
                } else {
                    None
                };
                cx.spawn(async move |panel_weak, cx| {
                    if let Some(mut wait_rx) = pr_in_flight {
                        let _ = wait_rx.wait_for(|done| *done).await;
                    }
                    let prereq_outcome = if let Some((prereq_tool, prereq_rx)) = initial_prereq {
                        let expected_mode = if prereq_tool == "open_inbox" {
                            crate::panels::PrAddonMode::Inbox
                        } else {
                            crate::panels::PrAddonMode::Detail
                        };
                        let outcome = prereq_rx.await.unwrap_or_else(|_| {
                            Err("Prerequisite PR transition cancelled.".into())
                        });
                        if outcome.is_err() {
                            let _ = panel_weak.update(cx, |panel, _| {
                                panel.clear_pr_addon_last_mode_if(&owner_for_revert, expected_mode);
                            });
                        }
                        outcome
                    } else if let Some((prereq_tool, prereq_args)) = pr_prerequisite {
                        let expected_mode = if prereq_tool == "open_inbox" {
                            crate::panels::PrAddonMode::Inbox
                        } else {
                            crate::panels::PrAddonMode::Detail
                        };
                        let prereq_rx = follow_host.update(cx, |host, cx| {
                            host.invoke_tool_with(
                                prereq_tool,
                                prereq_args,
                                TOOL_CALL_TIMEOUT,
                                scope,
                                cx,
                            )
                        });
                        let outcome = match prereq_rx {
                            Ok(rx) => rx.await.unwrap_or_else(|_| {
                                Err("Prerequisite PR transition cancelled.".into())
                            }),
                            Err(_) => Err("Panel host closed.".into()),
                        };
                        if outcome.is_err() {
                            let _ = panel_weak.update(cx, |panel, _| {
                                panel.clear_pr_addon_last_mode_if(&owner_for_revert, expected_mode);
                            });
                        }
                        outcome
                    } else {
                        Ok(serde_json::Value::Null)
                    };
                    let final_outcome = match prereq_outcome {
                        Ok(_) => {
                            let next_rx = follow_host.update(cx, |host, cx| {
                                host.invoke_tool_with(
                                    &follow_tool,
                                    tool_args,
                                    TOOL_CALL_TIMEOUT,
                                    scope,
                                    cx,
                                )
                            });
                            match next_rx {
                                Ok(rx) => rx
                                    .await
                                    .unwrap_or_else(|_| Err("Panel tool call cancelled.".into())),
                                Err(_) => Err("Panel host closed.".into()),
                            }
                        }
                        Err(err) => Err(err),
                    };
                    if let Some(done_tx) = transition_done_tx {
                        let _ = done_tx.send(true);
                    }
                    let _ = tx.send(final_outcome);
                })
                .detach();
                return Ok(rx);
            }
            let call_rx = host.update(cx, |host, cx| {
                host.invoke_tool_with(tool_name, tool_args, TOOL_CALL_TIMEOUT, scope, cx)
            });
            if is_pr_transition_tool {
                let (done_tx, done_rx) = tokio::sync::watch::channel(false);
                panel.track_pr_transition(done_rx);
                let (tx, rx) = tokio::sync::oneshot::channel();
                cx.spawn(async move |_, _| {
                    let outcome = call_rx
                        .await
                        .unwrap_or_else(|_| Err("Panel tool call cancelled.".into()));
                    let _ = done_tx.send(true);
                    let _ = tx.send(outcome);
                })
                .detach();
                return Ok(rx);
            }
            Ok(call_rx)
        })
    }

    /// Re-scans panel add-ons once when `mcp-addon` is not yet cached so newly staged add-ons are
    /// discovered before [`Self::handle_mcp_via_addon`] resolves the route.
    #[cfg(feature = "panel-mcp")]
    fn ensure_mcp_addon_loaded(&mut self, cx: &mut Context<'_, Self>) {
        use crate::panels::addons::MCP_ADDON_ID;
        if !self
            .panel_addons
            .iter()
            .any(|addon| addon.manifest.id == MCP_ADDON_ID)
        {
            self.reload_panel_addons(cx);
        }
    }

    /// Runs a legacy `mcp_connect` / `mcp_call` in the MCP add-on: the native store saves or
    /// selects the server without connecting, then one `connect_server` / `call_tool` acts on it
    /// by id. The native panel never connects or calls here, and nothing is retried.
    #[cfg(feature = "panel-mcp")]
    async fn handle_mcp_via_addon(
        this: gpui_kit::WeakEntity<Self>,
        request: conn_contract::AgentPanelRequest,
        owner: PanelOwner,
        window_handle: Option<gpui_kit::AnyWindowHandle>,
        mut resp: conn_contract::AgentPanelResponse,
        cx: &mut gpui_kit::AsyncApp,
    ) -> conn_contract::AgentPanelResponse {
        use crate::panels::addons::{
            MCP_ADDON_CALL_TOOL, MCP_ADDON_CONNECT_TOOL, MCP_ADDON_ID, McpAddonAction,
            McpAddonRoute, apply_mcp_addon_result, current_mcp_addon_route,
        };
        let Some(window_handle) = window_handle else {
            resp.ok = false;
            resp.error = Some("Conn window closed.".to_owned());
            return resp;
        };
        let started = window_handle.update(cx, |_, window, cx| {
            this.update(cx, |app, cx| {
                let is_shown = app.thread_panels.owner() == Some(&owner);
                let target = app.owner_panel_target(&owner, MCP_ADDON_ID)?;
                let addon = match current_mcp_addon_route(&app.panel_addons) {
                    McpAddonRoute::Ready(addon) => addon.clone(),
                    McpAddonRoute::Ineligible(error) => return Err(error),
                    McpAddonRoute::Absent => {
                        return Err(format!("Add-on panel '{MCP_ADDON_ID}' is not installed."));
                    }
                };
                let tool = if request.mcp_call.is_some() {
                    MCP_ADDON_CALL_TOOL
                } else {
                    MCP_ADDON_CONNECT_TOOL
                };
                if !is_shown {
                    // The user switched to another thread between scheduling and dispatch: run
                    // through the originating owner's hidden MCP page without touching the shown
                    // thread or refusing the action.
                    if addon.manifest.needs_project && !target.has_project {
                        return Err(format!(
                            "Add-on panel '{}' requires a project thread.",
                            addon.manifest.name
                        ));
                    }
                    let project_key = target.storage_project_key().to_owned();
                    let prepared = app.right_panel.read(cx).prepare_mcp_addon_action(
                        Some(project_key.as_str()),
                        conn_mcp_client::disk::AgentSelectionPolicy::Preserve,
                        request.mcp_server,
                        request.mcp_call,
                    );
                    let action = match prepared {
                        Ok(action) => action,
                        Err(error) => {
                            app.right_panel.update(cx, |panel, cx| {
                                panel.report_owner_mcp_preparation_failure(
                                    &owner,
                                    target.context,
                                    tool,
                                    window,
                                    cx,
                                );
                            });
                            return Err(error);
                        }
                    };
                    let (tool, args) = action.tool_call();
                    let rx = app.right_panel.update(cx, |panel, cx| {
                        panel.invoke_owner_mcp_tool(
                            &owner,
                            target.context,
                            tool,
                            args,
                            std::time::Duration::from_secs(90),
                            window,
                            cx,
                        )
                    });
                    return Ok::<(McpAddonAction, _), String>((action, rx));
                }
                // MCP works in every thread (#573); only an add-on that declares it needs a
                // project is refused on a thread without one, as for any add-on tool.
                if !app.shown_thread_has_project() && addon.manifest.needs_project {
                    return Err(format!(
                        "Add-on panel '{}' requires a project thread.",
                        addon.manifest.name
                    ));
                }
                // The MCP panel opens first, so a failure before the call is shown where the
                // user looks for it, as the native panel did.
                app.select_right_panel_tab(
                    conn_state::RightPanelTab::Addon(MCP_ADDON_ID.to_owned()),
                    cx,
                );
                let project_key = target.storage_project_key().to_owned();
                let prepared = app.right_panel.read(cx).prepare_mcp_addon_action(
                    Some(project_key.as_str()),
                    conn_mcp_client::disk::AgentSelectionPolicy::Select,
                    request.mcp_server,
                    request.mcp_call,
                );
                let action = match prepared {
                    Ok(action) => action,
                    Err(error) => {
                        app.right_panel.update(cx, |panel, cx| {
                            panel.report_mcp_addon_preparation_failure(tool, window, cx);
                        });
                        return Err(error);
                    }
                };
                let (tool, args) = action.tool_call();
                let rx = app.right_panel.update(cx, |panel, cx| {
                    panel.invoke_mcp_addon_tool(tool, args, window, cx)
                });
                Ok::<(McpAddonAction, _), String>((action, rx))
            })
        });
        let (action, rx) = match started {
            Ok(Ok(Ok(started))) => started,
            Ok(Ok(Err(error))) => {
                resp.ok = false;
                resp.error = Some(error);
                return resp;
            }
            _ => {
                resp.ok = false;
                resp.error = Some("Conn window closed.".to_owned());
                return resp;
            }
        };
        match rx.await {
            Ok(Ok(value)) => apply_mcp_addon_result(&action, value, &mut resp),
            Ok(Err(error)) => {
                resp.ok = false;
                resp.error = Some(error);
            }
            Err(_) => {
                resp.ok = false;
                resp.error = Some(
                    match action {
                        McpAddonAction::Connect { .. } => "MCP connect cancelled.",
                        McpAddonAction::Call { .. } => "MCP tool call cancelled.",
                    }
                    .to_owned(),
                );
            }
        }
        resp
    }

    /// Permanent environment-qualified storage key in `mcp.json` for `(environment, project_id)`.
    ///
    /// Both primary and linked environments use `{environment}:{project_id}` so neither side can
    /// read, overwrite, or inherit an unproven legacy raw `project_id` entry without explicit
    /// local human assignment. Pure (no disk I/O), so storage errors always flow through
    /// preparation and deliver sanitized notices to the verified owner's page.
    #[cfg(feature = "panel-mcp")]
    pub(super) fn mcp_scope(
        environment: Option<&str>,
        project: Option<&str>,
        is_scratch: impl FnOnce(&str) -> bool,
    ) -> crate::panels::McpEditorScope {
        use crate::panels::McpEditorScope;
        let (Some(env), Some(id)) = (environment, project) else {
            return McpEditorScope::Unresolved;
        };
        if id.trim().is_empty() {
            return McpEditorScope::General;
        }
        let key = format!("{env}:{id}");
        if is_scratch(id) {
            McpEditorScope::Scratch(key)
        } else {
            McpEditorScope::Project(key)
        }
    }

    /// Resolves `owner`'s authoritative shell entry (primary or linked) without conflating
    /// identical thread IDs across environments or falling back to the shown thread.
    pub(super) fn owner_panel_target(
        &self,
        owner: &PanelOwner,
        addon_id: &str,
    ) -> Result<OwnerPanelTarget, String> {
        let primary = self.primary_panel_environment();
        let (thread, project_root, linked_env) = if owner.environment == primary {
            if self.linked_environment_of_thread(&owner.thread).is_some() {
                return Err(format!(
                    "Thread '{}' belongs to a linked environment, not this Mac's primary environment.",
                    owner.thread
                ));
            }
            let thread = self.shell.find_thread(&owner.thread).ok_or_else(|| {
                format!(
                    "Thread '{}' is not available in environment '{}'.",
                    owner.thread, owner.environment
                )
            })?;
            let project_root = self
                .shell
                .project_for_thread(&owner.thread, &thread.project_id)
                .map(|project| project.workspace_root.clone());
            (thread, project_root, None)
        } else {
            let (linked_env_id, shell) = self
                .linked
                .shell_for_cache(&owner.environment)
                .map(|shell| (owner.environment.clone(), shell))
                .or_else(|| {
                    self.saved_environment_by_server_id(&owner.environment)
                        .and_then(|id| self.linked.shell_for_cache(&id).map(|shell| (id, shell)))
                })
                .ok_or_else(|| {
                    format!(
                        "Thread '{}' is not available in linked environment '{}'.",
                        owner.thread, owner.environment
                    )
                })?;
            let thread = shell.find_thread(&owner.thread).ok_or_else(|| {
                format!(
                    "Thread '{}' is not available in linked environment '{}'.",
                    owner.thread, owner.environment
                )
            })?;
            let project_root = shell
                .project_for_thread(&owner.thread, &thread.project_id)
                .map(|project| project.workspace_root.clone());
            (thread, project_root, Some(linked_env_id))
        };
        let has_project = !thread.project_id.is_empty()
            && !self.is_scratch_project_in_environment(
                linked_env.as_deref(),
                &thread.project_id,
                project_root.as_deref(),
            );
        let project_id = Some(thread.project_id.clone());
        // Match the foreground panel context (`sync_chat`): remote roots are valid metadata
        // for web panels, and the owner's own record decides the folder. A bound thread's root
        // is its folder and an invalid binding has none; only an unbound thread takes its
        // worktree or project root.
        let folder = conn_state::thread_details::ThreadRecord::from(thread).folder();
        let workspace_root = folder.root_or_else(|| thread.worktree_path.clone().or(project_root));
        // Every bridged host takes this MCP scope from its owner, whatever its panel id. It is
        // the project's MCP configuration, so it holds only an unbound local project thread's
        // workspace, never a bound folder: a binding widens no write scope. The Conn Server checks
        // a bound thread's folder for the MCP path tools itself.
        let mcp = crate::panels::web_panel::WebPanelMcpScope {
            project_key: (!thread.project_id.trim().is_empty())
                .then(|| format!("{}:{}", owner.environment, thread.project_id)),
            workspace_root: workspace_root
                .clone()
                .filter(|_| has_project && linked_env.is_none() && !folder.is_bound()),
        };
        Ok(OwnerPanelTarget {
            context: crate::panels::web_panel::WebPanelContext {
                #[cfg(feature = "panel-api")]
                requests_scope: conn_api_client::store::ApiProjectScope::new(
                    &owner.environment,
                    &thread.project_id,
                    linked_env.is_none() && self.primary_confirmed,
                ),
                owner_key: crate::panels::page_owner_key(owner, self.tab_sync.page_scope()),
                environment_id: Some(owner.environment.clone()),
                thread_id: Some(owner.thread.clone()),
                project_id,
                workspace_root,
                settings: crate::panels::addons::find_addon(addon_id, &self.panel_addons)
                    .and_then(|a| a.manifest.settings.clone()),
                mcp,
            },
            has_project,
        })
    }

    fn validate_addon_for_tool(
        &mut self,
        owner: &conn_state::PanelOwner,
        addon_id: &str,
        tool_name: &str,
        has_project: bool,
        cx: &mut Context<'_, Self>,
    ) -> Result<conn_state::RightPanelTab, String> {
        let mut live_tools_map = self.right_panel.read(cx).live_addon_tools(Some(owner), cx);
        let resolved_cached_id =
            crate::panels::addons::resolve_addon_id(addon_id, &self.panel_addons);
        let has_live_tool = live_tools_map
            .get(resolved_cached_id)
            .is_some_and(|tools| tools.iter().any(|t| t.name == tool_name));
        let addon = self.resolve_panel_addon(
            addon_id,
            if has_live_tool { None } else { Some(tool_name) },
            cx,
        );
        let Some(addon) = addon else {
            return Err(format!("Add-on panel '{addon_id}' is not installed."));
        };
        if let Some(reason) = addon.unavailable_reason() {
            return Err(reason);
        }

        if addon.manifest.needs_project && !has_project {
            return Err(format!(
                "Add-on panel '{}' requires a project thread.",
                addon.manifest.name
            ));
        }

        let live_tools = live_tools_map.remove(&addon.manifest.id);
        let declared_tools = live_tools.as_deref().unwrap_or(&addon.manifest.tools);
        let allowed_cold_webmcp = addon.manifest.webmcp && live_tools.is_none();
        if !allowed_cold_webmcp && !declared_tools.iter().any(|t| t.name == tool_name) {
            return Err(format_unknown_addon_tool(
                &addon.manifest.id,
                tool_name,
                declared_tools,
            ));
        }

        Ok(conn_state::RightPanelTab::Addon(addon.manifest.id))
    }
}

/// Thread and project context from the requesting environment.
impl ConnMacApp {
    /// Mounts the panels whose service sessions a recovery pass found (owner keys
    /// `"<environment>:<thread>\u{1f}<panel id>"`): the shown owner's in the foreground, every
    /// other owner's parked, each with its owner's real context so the recorded session still
    /// fits. Any owner whose thread or add-on catalog has not arrived yet is retained and retried
    /// as primary/linked shells and Orbit panel add-ons sync, until claimed or expired.
    pub(crate) fn mount_recovered_panels(
        &mut self,
        owners: &std::collections::BTreeSet<String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.pending_recovered_panel_owners
            .extend(owners.iter().cloned());
        self.retry_pending_recovered_panels(window, cx);
    }

    pub(crate) fn retry_pending_recovered_panels(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.pending_recovered_panel_owners.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_recovered_panel_owners);
        let mut remaining = std::collections::BTreeSet::new();
        for key in pending {
            let Some((owner_key, addon_id)) = key.split_once('\u{1f}') else {
                continue;
            };
            let Some((owner, scope)) = crate::panels::owner_of_page_key(owner_key) else {
                continue;
            };
            if conn_panel_browser::panel_session::PanelSessions::recorded(&key, cx).is_none() {
                continue;
            }
            // A page of another profile waits for that profile, or expires.
            let target = self.owner_panel_target(&owner, addon_id);
            let Some(target) = target.ok().filter(|_| scope == self.tab_sync.page_scope()) else {
                remaining.insert(key);
                continue;
            };
            let tab = conn_state::RightPanelTab::Addon(addon_id.to_owned());
            let mounted = self.right_panel.update(cx, |panel, cx| {
                if let Ok(host) =
                    panel.ensure_owner_web_panel(&owner, &tab, target.context, window, cx)
                {
                    host.update(cx, |host, _| host.set_tab_open(true));
                    true
                } else {
                    false
                }
            });
            if !mounted {
                remaining.insert(key);
            }
        }
        self.pending_recovered_panel_owners = remaining;
    }

    /// Retries any unclaimed recovered panel sessions on the app window after shells or panel
    /// add-ons update.
    pub(crate) fn schedule_recovered_panel_retry(&self, cx: &mut Context<'_, Self>) {
        if self.pending_recovered_panel_owners.is_empty() {
            return;
        }
        let Some(window_handle) = self.preview_window else {
            return;
        };
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = window_handle.update(cx, move |_, window, cx| {
                let _ = weak.update(cx, |app, cx| {
                    app.retry_pending_recovered_panels(window, cx);
                });
            });
        });
    }
}

/// Where agent tool `tool` took the Pull requests page: a pull request, or `Some(None)` for its
/// inbox. `None` when it went nowhere, or `answer` does not say where. The page names the pull
/// request it shows; one from before it did leaves the arguments to tell.
fn pull_request_shown_by(
    tool: &str,
    args: &serde_json::Value,
    answer: &serde_json::Value,
) -> Option<Option<conn_state::thread_tabs::Destination>> {
    use crate::panels::pull_request_of;
    match tool {
        "open_inbox" => Some(None),
        "open_pull_request" => pull_request_of(answer)
            .or_else(|| pull_request_of(args))
            .map(Some),
        "open_detail" | "switch_tab" => pull_request_of(answer).map(Some),
        _ => None,
    }
}

pub(super) struct OwnerPanelTarget {
    pub(super) context: crate::panels::web_panel::WebPanelContext,
    has_project: bool,
}

#[cfg(feature = "panel-mcp")]
impl OwnerPanelTarget {
    fn storage_project_key(&self) -> &str {
        self.context
            .mcp
            .project_key
            .as_deref()
            .unwrap_or(conn_mcp_client::bridge::DEFAULT_PROJECT_KEY)
    }
}

fn format_unknown_addon_tool(
    panel_id: &str,
    tool_name: &str,
    declared: &[crate::panels::addons::PanelAddonTool],
) -> String {
    if declared.is_empty() {
        return format!("Add-on panel '{panel_id}' does not declare any tools.");
    }
    let names: Vec<&str> = declared.iter().map(|t| t.name.as_str()).collect();
    format!(
        "Panel '{panel_id}' does not declare tool '{tool_name}'. Available tools: {}.",
        names.join(", ")
    )
}

#[cfg(all(test, feature = "panel-mcp"))]
#[test]
fn remote_scratch_thread_finds_unowned_legacy_bucket() {
    use crate::panels::McpEditorScope;
    let raw = "project:2841f20a820e72ff";
    let env = "19d47977";
    let McpEditorScope::Scratch(key) = ConnMacApp::mcp_scope(Some(env), Some(raw), |_| true) else {
        panic!("remote scratch lost its project");
    };
    let mut store = conn_mcp_client::store::McpServerStore::default();
    for (id, name) in [("saved-id", "Existing server"), ("draft-id", "")] {
        store
            .project_mut(raw)
            .add(conn_mcp_client::servers::McpServerDraft {
                id: id.into(),
                name: name.into(),
                ..Default::default()
            });
    }
    assert_eq!(store.unclaimed_legacy_project(env, raw, &key), Some(2));
    assert!(
        store
            .legacy_assignment_hint(&key)
            .unwrap()
            .contains("assign_legacy_servers")
    );
}
