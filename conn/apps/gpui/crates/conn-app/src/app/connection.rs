//! Connecting to a server: direct servers, Orbit targets and the environment reset between them.

use conn_client::{ClientEvent, Connection, ConnectionStatus, ServerConfig, StartOptions};
use conn_state::ShellState;
use gpui_kit::Context;

use super::{ConnApp, default_device_name};

/// Whether a [`ConnectionStatus::Failed`] status represents an authentication/authorization
/// refusal from `conn-server` (or a rejected pairing token exchange).
///
/// Checks [`Connection::auth_rejected`] and [`conn_client::AUTH_REJECTED_MESSAGE`] first so
/// structured 401/403 handshake rejections from `conn-client` are always recognized, while
/// preserving matching for legacy/HTTP error messages (`401`, `auth`, `unauthorized`).
pub(super) fn is_auth_failure(connection: Option<&Connection>, message: &str) -> bool {
    if connection.is_some_and(Connection::auth_rejected) {
        return true;
    }
    if message == conn_client::AUTH_REJECTED_MESSAGE {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    message.contains("401") || lower.contains("auth") || lower.contains("unauthorized")
}

impl ConnApp {
    /// Display name advertised to `conn-server` on the `panels.requests` stream.
    pub(super) fn device_name(&self) -> String {
        self.orbit
            .node
            .as_ref()
            .map(|n| n.name.clone())
            .unwrap_or_else(default_device_name)
    }

    /// Opens a connection with every app-wide stream: the shell, the server config (the provider
    /// catalog) and panel requests. The launch and a server switch both connect through here.
    ///
    /// Orbit sessions pass `stop_on_auth_rejection = true` so a 401/403 handshake ends with
    /// [`ConnectionStatus::Failed`] instead of retrying a revoked bearer forever, allowing the app
    /// to evict the stale bearer and re-pair through Orbit Gateway.
    pub(super) fn start_connection(
        config: ServerConfig,
        device_name: String,
        stop_on_auth_rejection: bool,
    ) -> (Connection, tokio::sync::mpsc::Receiver<ClientEvent>) {
        let (connection, events) = Connection::start_with_options(
            config,
            crate::live::RT.handle(),
            StartOptions {
                stop_on_auth_rejection,
                ..StartOptions::default()
            },
        );
        connection.subscribe_shell_with_idle_subagents();
        connection.subscribe_server_config();
        connection.set_hosts_agent_tabs(crate::runtime_warmup::hosts_agent_tabs());
        connection.subscribe_panel_requests(Some(device_name));
        (connection, events)
    }

    /// Forgets the old server's shell, threads and selection when the app switches servers.
    /// Right-panel tabs stay: they are not the server's, and the thread may come back.
    pub(super) fn reset_environment_state(&mut self) {
        self.threads.reset();
        self.primary_confirmed = false;
        self.reset_linked_environments();
        self.scratch_project_id = None;
        self.scratch_workspace_root = None;
        self.shell = ShellState::default();
        self.server_config = std::sync::Arc::default();
        self.ended_threads.clear();
        self.reset_question_recovery();
        self.reset_child_approvals();
        self.reset_speculative();
        self.reset_annotations();
        self.files_subscription = None;
        self.layout.selected_thread_id = None;
        self.layout.selected_project_id = None;
        // Drafts belong to their environment; this connection ends any launch in flight.
        self.park_active_draft();
        self.drafts.clear_launching();
    }

    /// Switches the active live `conn-server` connection to a new [`ServerConfig`] (e.g. an Orbit
    /// Node or Instance), cleanly resetting shell/thread state and updating chat & right panels.
    pub(super) fn connect_to_server_config(
        &mut self,
        config: ServerConfig,
        orbit_server_id: Option<String>,
        label: Option<String>,
        allow_auth_repair: bool,
        cx: &mut Context<'_, Self>,
    ) {
        // This connection replaces any target read still out: stop it.
        self.stop_target_read();
        self.connection_gen = self.connection_gen.wrapping_add(1);
        let generation = self.connection_gen;
        self.server_url = Some(config.http_base_url.to_string());
        self.server_label = label;
        self.status = Some(ConnectionStatus::Connecting);
        // Another server: its connection starts its own grace.
        self.forget_connection(None);
        self.watch_primary_status(&ConnectionStatus::Connecting, cx);
        self.orbit.active_server_id = orbit_server_id.clone();
        self.orbit.connecting_server_id = orbit_server_id.clone();
        self.orbit.primary_can_repair_auth = allow_auth_repair && orbit_server_id.is_some();
        self.orbit.notice = None;
        // Switching away from an already-connected server forgets any launch-time restore target
        // from the previous server; initial auto-connect from the demo fixture keeps it intact.
        if self.connection.is_some() {
            self.pending_restore_thread_id = None;
            self.pending_restore_right_panel = None;
        }
        self.reset_environment_state();

        let (connection, events) =
            Self::start_connection(config, self.device_name(), orbit_server_id.is_some());
        Self::pump_events(generation, orbit_server_id, events, cx);

        self.connection = Some(connection.clone());
        if let Some(env) = self.server_url.clone() {
            self.start_engine(&env, connection.clone(), cx);
        }
        let environment_key = self.server_url.clone();
        self.chat.update(cx, |chat, cx| {
            chat.set_error(None, cx);
            chat.set_environment_key(environment_key);
            chat.set_connection(Some(connection.clone()), cx);
        });
        self.push_server_config(cx);
        self.right_panel
            .update(cx, |panel, cx| panel.set_connection(Some(connection), cx));
        self.sync_chat(cx);
        self.sync_linked_environments(cx);
        self.refresh_settings_orbit_info(cx);
        cx.notify();
    }

    /// Connects directly to a user-entered `conn-server` pairing URL or base URL + bearer token
    /// from Settings → Connections, persisting the bearer for automatic reconnect on next launch.
    pub(super) fn connect_direct_server(
        &mut self,
        raw_url: String,
        bearer_token: String,
        cx: &mut Context<'_, Self>,
    ) {
        let token_opt = (!bearer_token.trim().is_empty()).then_some(bearer_token.as_str());
        let parsed = match conn_desktop::server_store::parse_server_input(&raw_url, token_opt) {
            Ok(parsed) => parsed,
            Err(err) => {
                self.orbit.notice = Some(err);
                self.refresh_settings_orbit_info(cx);
                cx.notify();
                return;
            }
        };
        self.env_pinned_server = false;
        let (http_base_url, credential, immediate_bearer) = match parsed {
            conn_desktop::server_store::ParsedServerInput::Pairing {
                http_base_url,
                pairing_code,
            } => (
                http_base_url,
                conn_client::Credential::PairingCode(pairing_code),
                None,
            ),
            conn_desktop::server_store::ParsedServerInput::Bearer {
                http_base_url,
                bearer,
            } => (
                http_base_url,
                conn_client::Credential::Bearer(bearer.clone()),
                Some(bearer),
            ),
        };
        let label = http_base_url
            .host_str()
            .map(|h| match http_base_url.port() {
                Some(port) => format!("{h}:{port}"),
                None => h.to_owned(),
            });
        if let Some(bearer) = immediate_bearer {
            let saved = conn_desktop::server_store::SavedServerConfig::new(
                http_base_url.to_string(),
                label.clone(),
                bearer,
            );
            if let Err(err) = saved.save_default() {
                eprintln!("server store: failed to persist direct server: {err}");
            }
        }
        self.connect_to_server_config(
            ServerConfig {
                http_base_url,
                credential,
            },
            None,
            label,
            false,
            cx,
        );
    }

    /// Whether an automatic Orbit held-session re-pair may run for `server_id`.
    pub(super) fn can_repair_orbit_target(&self, server_id: &str) -> bool {
        #[cfg(test)]
        if crate::orbit_sync::held_session_gateway::has_script(server_id) {
            return true;
        }
        let _ = server_id;
        crate::orbit_sync::orbit_sync_enabled_by_env()
    }

    /// Connects to an Orbit Node or running Orbit Instance, reusing a cached local bearer token
    /// when available or retrieving the Instance’s held session from Orbit Gateway.
    pub(crate) fn connect_orbit_target(&mut self, server_id: String, cx: &mut Context<'_, Self>) {
        let Some(target) = self.orbit.fleet.find_by_server_id(&server_id).cloned() else {
            if !self.orbit.sessions.is_instance(&server_id)
                && let Some(saved) = self.orbit.sessions.sessions.get(&server_id).cloned()
                && let Ok(http_base_url) = url::Url::parse(&saved.url)
                && !saved.bearer.is_empty()
            {
                self.connect_to_server_config(
                    ServerConfig {
                        http_base_url,
                        credential: conn_client::Credential::Bearer(saved.bearer),
                    },
                    Some(server_id),
                    Some(saved.label),
                    true,
                    cx,
                );
                return;
            }
            self.orbit.notice = Some(format!("Orbit target {server_id} was not found."));
            self.refresh_settings_orbit_info(cx);
            return;
        };

        if let Some(bearer) = self
            .orbit
            .sessions
            .bearer_for(&server_id)
            .map(str::to_owned)
            && let Ok(http_base_url) = url::Url::parse(&target.url)
        {
            let config = ServerConfig {
                http_base_url,
                credential: conn_client::Credential::Bearer(bearer),
            };
            self.connect_to_server_config(
                config,
                Some(target.server_id.clone()),
                Some(target.display_title()),
                true,
                cx,
            );
            return;
        }

        self.fetch_and_connect_orbit_target(server_id, target.display_title(), cx);
    }

    /// Fetches a held session for `server_id` from Orbit Gateway and connects as the primary
    /// server. Does not require `self.orbit.fleet` to be populated yet (e.g. cold-launch auth
    /// rejection recovery before the initial fleet fetch finishes).
    pub(super) fn fetch_and_connect_orbit_target(
        &mut self,
        server_id: String,
        target_title: String,
        cx: &mut Context<'_, Self>,
    ) {
        self.orbit.connecting_server_id = Some(server_id.clone());
        self.orbit.notice = Some(format!("Connecting to {target_title}…"));
        self.refresh_settings_orbit_info(cx);
        cx.notify();

        // The read can take up to 60 s. A later choice of primary, another target read or any
        // connection, replaces it; its answer then changes nothing. Each also stops it, so no
        // replaced read keeps polling the Gateway.
        self.orbit.target_read_generation = self.orbit.target_read_generation.wrapping_add(1);
        let read = (self.orbit.target_read_generation, self.connection_gen);
        self.stop_target_read();
        let task = crate::live::RT.spawn(crate::orbit_sync::orbit_held_session(server_id.clone()));
        self.orbit.target_read = Some(task.abort_handle());
        cx.spawn(async move |this, cx| {
            let outcome = match task.await {
                Ok(res) => res,
                Err(err) => Err(conn_desktop::orbit::ProfileError::Unreachable(
                    err.to_string(),
                )),
            };
            let _ = this.update(cx, |app, cx| match outcome {
                _ if (app.orbit.target_read_generation, app.connection_gen) != read => {}
                Ok(session) => {
                    app.orbit.target_read = None;
                    let config = ServerConfig {
                        http_base_url: session.url,
                        credential: conn_client::Credential::Bearer(session.access_token.clone()),
                    };
                    app.orbit.sessions.record_bearer(
                        server_id.clone(),
                        config.http_base_url.to_string(),
                        target_title.clone(),
                        session.access_token,
                    );
                    if let Some(target) = app.orbit.fleet.find_by_server_id(&server_id) {
                        if target.is_instance() {
                            app.orbit
                                .sessions
                                .instance_server_ids
                                .insert(server_id.clone());
                        } else {
                            app.orbit.sessions.instance_server_ids.remove(&server_id);
                        }
                    }
                    app.orbit.persist_sessions();
                    // A freshly-paired bearer must reach Connected before another automatic
                    // auth-rejection re-pair is allowed, preventing hot-loops against a server
                    // rejecting even the Gateway's current held session.
                    app.connect_to_server_config(
                        config,
                        Some(server_id),
                        Some(target_title),
                        false,
                        cx,
                    );
                }
                Err(err) => {
                    app.orbit.target_read = None;
                    eprintln!("orbit pairing failed for {target_title}: {err}");
                    app.orbit.connecting_server_id = None;
                    app.orbit.notice = Some(format!("Pairing failed for {target_title}: {err}"));
                    app.refresh_settings_orbit_info(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Aborts the held-session read `connect_orbit_target` left out, if any: its future is
    /// dropped, so it polls the Gateway no more. The server's hold Operation is shared and stays.
    fn stop_target_read(&mut self) {
        if let Some(read) = self.orbit.target_read.take() {
            read.abort();
        }
    }
}
