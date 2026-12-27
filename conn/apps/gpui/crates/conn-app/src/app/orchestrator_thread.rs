//! `startOrchestratorThread`: a panel starts a new General thread on the orchestrator Node.
//!
//! The orchestrator is the Node General already picks (the fleet's primary agent Node), which
//! may be the primary connection. The thread starts there or nowhere: an unknown or unconnected
//! Node, or a General project it cannot make, shows an error, starts nothing and keeps the prompt
//! in a banner of its own (Copy prompt), on screen even when the panel was maximized. Each
//! request opens a draft of its own, so a parked draft and the text in the open composer stay as
//! they were; a launch that fails leaves the prompt in that new draft.

use conn_client::{Connection, ConnectionStatus};
use gpui_kit::{Context, Window};

use super::ConnMacApp;
use super::linked::AgentNode;

impl ConnMacApp {
    /// Starts a new General thread on the orchestrator Node with `prompt` as its first message
    /// and shows it.
    pub(crate) fn start_orchestrator_thread(
        &mut self,
        prompt: String,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        let (environment, connection) = match self.agent_node() {
            AgentNode::Unknown => {
                return self.refuse_orchestrator_thread(
                    "No orchestrator node is set in Orbit, so no thread was started.".to_owned(),
                    prompt,
                    cx,
                );
            }
            AgentNode::Unavailable(label) => {
                return self.refuse_orchestrator_thread(
                    format!(
                        "The orchestrator node {label} is not connected, so no thread was started."
                    ),
                    prompt,
                    cx,
                );
            }
            AgentNode::Primary => match self
                .connection
                .clone()
                .filter(|_| matches!(self.status, Some(ConnectionStatus::Connected)))
            {
                Some(connection) => (None, connection),
                None => {
                    return self.refuse_orchestrator_thread(
                        "The orchestrator node is not connected, so no thread was started."
                            .to_owned(),
                        prompt,
                        cx,
                    );
                }
            },
            AgentNode::Linked(environment, connection) => (Some(environment), connection),
        };
        if let Some(project_id) = self.general_project_on(environment.as_deref()) {
            self.launch_orchestrator_draft(project_id, &connection, prompt, window, cx);
            return;
        }
        let window = window.map(|w| w.window_handle());
        cx.spawn(async move |this, cx| {
            use conn_contract::rpc::projects::ensure_scratch;
            let result = connection
                .call::<ensure_scratch::Payload, ensure_scratch::Success>(
                    "projects.ensureScratch",
                    &conn_contract::ServerProbePayload {},
                )
                .await;
            let project = match result {
                Ok(project) => project,
                Err(err) => {
                    let _ = this.update(cx, |app, cx| {
                        app.refuse_orchestrator_thread(
                            format!("Could not start the orchestrator thread. {err}"),
                            prompt,
                            cx,
                        );
                    });
                    return;
                }
            };
            let launch = move |app: &mut ConnMacApp,
                               window: Option<&mut Window>,
                               cx: &mut Context<'_, ConnMacApp>| {
                match environment {
                    Some(environment) => {
                        app.record_linked_scratch(project.project_id.clone(), environment);
                    }
                    None => app.scratch_project_id = Some(project.project_id.clone()),
                }
                app.launch_orchestrator_draft(project.project_id, &connection, prompt, window, cx);
            };
            match window {
                Some(window) => {
                    let _ = window.update(cx, |_, window, cx| {
                        this.update(cx, |app, cx| launch(app, Some(window), cx))
                    });
                }
                None => {
                    let _ = this.update(cx, |app, cx| launch(app, None, cx));
                }
            }
        })
        .detach();
    }

    /// The listed, unarchived General (scratch) project of `environment` (`None`: the primary).
    fn general_project_on(&self, environment: Option<&str>) -> Option<String> {
        self.shell
            .projects
            .iter()
            .find(|p| {
                p.archived_at.is_none()
                    && self.linked_environment_of_project(&p.id) == environment
                    && self.is_scratch_project(&p.id, Some(&p.workspace_root))
            })
            .map(|p| p.id.clone())
    }

    /// Opens a new draft of its own in General `project_id`, never the project's parked one,
    /// and launches it with `prompt` on `connection`.
    fn launch_orchestrator_draft(
        &mut self,
        project_id: String,
        connection: &Connection,
        prompt: String,
        mut window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        // The draft launches on its project's connection: it must be the orchestrator's.
        if !self
            .connection_for_project(&project_id)
            .is_some_and(|c| c.same_connection(connection))
        {
            return self.refuse_orchestrator_thread(
                "The orchestrator node's General project is on another machine, so no thread was \
                 started."
                    .to_owned(),
                prompt,
                cx,
            );
        }
        self.user_selected_thread = true;
        self.pending_restore_thread_id = None;
        let session = self.new_draft_session(project_id, cx);
        self.park_active_draft();
        self.activate_draft(session, window.as_deref_mut(), cx);
        self.launch_draft(prompt, Vec::new(), window, cx);
    }

    /// Shows why no orchestrator thread started, with `prompt` kept in a banner of its own for
    /// Copy prompt; no draft or composer changes. A maximized panel gives the chat its column
    /// back, so the banner is on screen.
    fn refuse_orchestrator_thread(
        &mut self,
        message: String,
        prompt: String,
        cx: &mut Context<'_, Self>,
    ) {
        log::warn!("startOrchestratorThread: {message}");
        self.chat.update(cx, |chat, cx| {
            chat.show_unstarted_prompt(message, prompt, cx)
        });
        if self.layout.right_panel_open && self.right_panel_maximized {
            self.toggle_right_panel_maximized(cx);
        }
    }
}
