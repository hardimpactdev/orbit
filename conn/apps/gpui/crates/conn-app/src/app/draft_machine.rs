//! Which fleet machine an unsent General draft launches on.
//!
//! A fresh General draft starts on the fleet's primary agent Node, and the composer's machine
//! picker moves an unsent draft to another one ([`ConnMacApp::select_draft_machine`]). The draft
//! names its machine by Orbit server id ([`DraftMachine`]), so everything it uses (connection,
//! model catalog, General project, uploads, launch) is that machine's before its project is even
//! known, and a machine that is not connected refuses the launch instead of passing it on.

use conn_client::Connection;
use conn_desktop::orbit::{OrbitServerTarget, OrbitTargetStatus};
use gpui_kit::{Context, Window};

use crate::chat::{MachineChoice, MachinePicker, MachineState};
use crate::drafts::{DraftMachine, DraftThreadState};

use super::ConnMacApp;

/// A model choice as a draft keeps it: provider instance, model and options.
pub(super) type DraftModel = (
    Option<String>,
    Option<String>,
    Option<serde_json::Map<String, serde_json::Value>>,
);

/// Where a draft launches: its environment (`None`: the primary one) and that one's connection.
pub(super) struct LaunchTarget {
    pub(super) environment: Option<String>,
    pub(super) connection: Connection,
}

/// Why `label` can't start a thread now, and what to do about it. It never quotes what the
/// connection or the Hub answered: that can hold a session's credentials.
fn machine_problem(label: &str, state: MachineState) -> String {
    match state {
        MachineState::Ready | MachineState::Connecting | MachineState::NotConnected => format!(
            "{label} is not connected yet. Try again in a moment, or choose another machine."
        ),
        MachineState::Offline => format!(
            "{label} is offline. Choose another machine for this thread, or wait for it to reconnect."
        ),
        MachineState::Failed => format!(
            "Couldn’t connect to {label}. Choose another machine for this thread, or try again."
        ),
        MachineState::TurnedOff => format!(
            "{label} is turned off in Settings › Connections. Turn it on, or choose another machine."
        ),
        MachineState::Unavailable => {
            format!("{label} is no longer available in Orbit. Choose another machine.")
        }
    }
}

/// `text` with the credentials a server's message can quote masked: bearer tokens, `key=value`
/// and `"key":"value"` secrets, and passwords in URLs.
pub(super) fn redact_credentials(text: &str) -> String {
    use std::sync::LazyLock;
    static RULES: LazyLock<Vec<(fancy_regex::Regex, &str)>> = LazyLock::new(|| {
        [
            (r"(?i)\b(bearer|basic)\s+[^\s,;'\x22]+", "$1 <redacted>"),
            (
                r"(?i)([\w-]*(?:token|secret|password|passwd|api[_-]?key|authorization|credential)[\w-]*['\x22]?\s*[:=]\s*['\x22]?)(?!(?:bearer|basic)\s)[^\s,;&'\x22}]+",
                "$1<redacted>",
            ),
            (r"(://)[^/\s@]+@", "$1<redacted>@"),
        ]
        .into_iter()
        .filter_map(|(rule, mask)| Some((fancy_regex::Regex::new(rule).ok()?, mask)))
        .collect()
    });
    RULES.iter().fold(text.to_owned(), |text, (rule, mask)| {
        rule.try_replacen(&text, 0, *mask)
            .map_or_else(|_| "<redacted>".to_owned(), std::borrow::Cow::into_owned)
    })
}

impl ConnMacApp {
    /// The fleet's primary agent Node, where a fresh General draft starts.
    pub(super) fn agent_machine(&self) -> Option<DraftMachine> {
        self.orbit
            .fleet
            .select_primary_agent_node(None)
            .map(|node| DraftMachine {
                server_id: node.server_id.clone(),
                label: node.label.clone(),
            })
    }

    fn fleet_node(&self, server_id: &str) -> Option<&OrbitServerTarget> {
        self.orbit
            .fleet
            .nodes
            .iter()
            .find(|node| node.server_id == server_id)
    }

    /// How machine `server_id` stands: what Orbit says of the Node, then its connection here.
    fn machine_state(&self, server_id: &str) -> MachineState {
        let Some(node) = self.fleet_node(server_id) else {
            // Orbit listed the fleet without it, whatever its connection does. Before that (or
            // with Orbit off) only the connection says anything.
            return if self.orbit.fleet_known {
                MachineState::Unavailable
            } else {
                self.connection_state(server_id)
            };
        };
        if node.cleanup_pending || node.status != OrbitTargetStatus::Registered {
            return MachineState::Unavailable;
        }
        match self.connection_state(server_id) {
            // Nothing tried it yet and Orbit knows the host is off.
            MachineState::NotConnected
                if self.orbit.fleet.registry_nodes.iter().any(|row| {
                    row.confirmed_offline
                        && node
                            .node_name()
                            .is_some_and(|name| name.eq_ignore_ascii_case(&row.name))
                }) =>
            {
                MachineState::Offline
            }
            state => state,
        }
    }

    /// The machine a draft can be put on under `server_id`: a Node of the fleet, or, while Orbit
    /// has not listed one, the primary connection, so a New thread that waits for Orbit can still
    /// be sent on purpose.
    fn pickable_machine(&self, server_id: &str) -> Option<DraftMachine> {
        if let Some(node) = self.fleet_node(server_id) {
            return Some(DraftMachine {
                server_id: node.server_id.clone(),
                label: node.label.clone(),
            });
        }
        (self.orbit.fleet_pending && server_id == self.primary_environment_id()).then(|| {
            DraftMachine {
                server_id: server_id.to_owned(),
                label: self.primary_environment_label(),
            }
        })
    }

    /// The linked environment that lists `project_id` now, as a project draft keeps it.
    pub(super) fn project_home(&self, project_id: &str) -> Option<DraftMachine> {
        let environment = self.linked_environment_of_project(project_id)?;
        let label = self.orbit.fleet.find_by_server_id(environment).map_or_else(
            || self.linked_environment_label(environment),
            OrbitServerTarget::display_title,
        );
        Some(DraftMachine {
            server_id: environment.to_owned(),
            label,
        })
    }

    /// The linked environment `draft` lives on; `None` is the primary one. A General draft's
    /// machine decides, whether its General project is known yet or not. A project draft's home
    /// does, whether that environment still lists the project or not.
    pub(super) fn linked_environment_of_draft(&self, draft: &DraftThreadState) -> Option<String> {
        match draft.machine.as_ref().or(draft.home.as_ref()) {
            Some(machine) => (machine.server_id != self.primary_environment_id())
                .then(|| machine.server_id.clone()),
            None => self
                .linked_environment_of_project(&draft.project_id)
                .map(str::to_owned),
        }
    }

    pub(super) fn connection_for_draft(&self, draft: &DraftThreadState) -> Option<Connection> {
        match self.linked_environment_of_draft(draft) {
            Some(environment) => self.linked_connection(&environment),
            None => self.connection.clone(),
        }
    }

    /// The listed, unarchived General (scratch) project of `environment` (`None`: the primary).
    pub(super) fn general_project_on(&self, environment: Option<&str>) -> Option<String> {
        self.shell
            .projects
            .iter()
            .find(|p| {
                p.archived_at.is_none()
                    && self.linked_environment_of_project(&p.id) == environment
                    && self.is_scratch_project_in_environment(
                        environment,
                        &p.id,
                        Some(&p.workspace_root),
                    )
            })
            .map(|p| p.id.clone())
    }

    /// Remembers the General project `environment` made, until its shell lists it.
    pub(super) fn record_scratch(&mut self, project_id: String, environment: Option<String>) {
        match environment {
            Some(environment) => self.record_linked_scratch(project_id, environment),
            None => self.scratch_project_id = Some(project_id),
        }
    }

    /// The slot New thread opens the General draft of `machine` from.
    fn general_draft_key(&self, machine: &DraftMachine) -> String {
        self.project_draft_key(&format!("general@{}", machine.server_id))
    }

    /// The model a new thread in `project_id` on `environment` starts with: the project's
    /// default, else its latest thread's. Only that environment's own projects and threads count.
    pub(super) fn project_model(
        &self,
        project_id: &str,
        environment: Option<&str>,
    ) -> Option<DraftModel> {
        let shell = match environment {
            Some(environment) => self.linked.shell_for_cache(environment)?,
            None => &self.shell,
        };
        let template = shell
            .threads_for_project(project_id)
            .find(|t| self.linked_environment_of_thread(&t.id) == environment);
        let selection = shell
            .project(project_id)
            .and_then(|p| p.default_model_selection.as_ref())
            .or_else(|| template.map(|t| &t.model_selection))?;
        let value = conn_contract::to_json(selection);
        let instance = value
            .get("instanceId")
            .or_else(|| value.get("provider"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .or_else(|| template.map(|t| t.provider_instance_id.clone()));
        let model = value
            .get("model")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let options = value
            .get("options")
            .and_then(conn_state::providers::model_options_from_json);
        Some((instance, model, options))
    }

    /// Opens the General draft of `machine`: the one New thread left there, else a fresh one. It
    /// shows at once; its General project follows ([`Self::advance_draft_machine`]).
    pub(super) fn open_general_draft_on(
        &mut self,
        machine: DraftMachine,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) -> String {
        self.user_selected_thread = true;
        self.pending_restore_thread_id = None;
        let environment =
            (machine.server_id != self.primary_environment_id()).then(|| machine.server_id.clone());
        let project = self.general_project_on(environment.as_deref());
        let key = self.general_draft_key(&machine);
        // Before drafts named a machine, General's was behind its project.
        let project_key = project.as_deref().map(|id| self.project_draft_key(id));
        let mut fresh = self.new_draft_session(project.unwrap_or_default(), environment, cx);
        self.park_active_draft();
        let mut session = self
            .drafts
            .take_for_project(&key)
            .or_else(|| self.drafts.take_for_project(&project_key?))
            .unwrap_or_else(|| {
                fresh.machine = Some(machine.clone());
                fresh
            });
        session.machine = Some(machine);
        let id = session.draft_id.clone();
        self.drafts.map(&key, &id);
        self.activate_draft(session, window, cx);
        id
    }

    /// The machine picker's choice: the unsent draft becomes a General draft on `server_id`, with
    /// its text and none of the settings that belong to the machine it leaves. Choosing the
    /// draft's own machine again retries it.
    pub(crate) fn select_draft_machine(&mut self, server_id: &str, cx: &mut Context<'_, Self>) {
        let Some(draft) = self.draft.as_ref().filter(|draft| !draft.launching) else {
            return;
        };
        // The picker is locked then: the files are on the machine they were uploaded to.
        if self.draft_holds_files(&draft.draft_id, cx) {
            return;
        }
        let Some(machine) = self.pickable_machine(server_id) else {
            self.sync_machine_picker(cx);
            return;
        };
        let state = self.machine_state(server_id);
        let moved = draft.machine.as_ref().map(|m| &m.server_id) != Some(&machine.server_id);
        self.machine_problem = None;
        if !state.selectable() {
            self.show_machine_problem(machine_problem(&machine.label, state), cx);
            self.sync_machine_picker(cx);
            return;
        }
        if moved {
            self.put_draft_on(machine, cx);
        }
        self.chat.update(cx, |chat, cx| chat.set_error(None, cx));
        self.connect_for_draft(server_id, cx);
        self.sync_chat(cx);
        self.advance_draft_machine(cx);
        self.settle_drafts(cx);
        cx.notify();
    }

    fn draft_holds_files(&self, draft_id: &str, cx: &gpui_kit::App) -> bool {
        let mut files = 0;
        self.chat.read(cx).visit_drafts(cx, |id, _, count| {
            if id == draft_id {
                files = count;
            }
        });
        files > 0
    }

    /// Makes the open draft a General draft on `machine`. Its id, text and modes stay; its
    /// project, checkout and model were the machine's it leaves.
    fn put_draft_on(&mut self, machine: DraftMachine, cx: &mut Context<'_, Self>) {
        let environment =
            (machine.server_id != self.primary_environment_id()).then(|| machine.server_id.clone());
        let project_id = self
            .general_project_on(environment.as_deref())
            .unwrap_or_default();
        let (instance, model, options) = self
            .project_model(&project_id, environment.as_deref())
            .unwrap_or_default();
        let key = self.general_draft_key(&machine);
        // New thread opens a draft on the agent, so only a draft there sits behind it.
        let on_agent = self
            .agent_machine()
            .is_some_and(|agent| agent.server_id == machine.server_id);
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        draft.machine = Some(machine);
        draft.home = None;
        draft.machine_pick = draft.machine_pick.wrapping_add(1);
        draft.scratch_requested = false;
        draft.awaits_fleet = false;
        draft.unproven_project = false;
        draft.project_id = project_id;
        draft.model_instance_id = instance;
        draft.model_slug = model;
        draft.model_options = options;
        draft.use_worktree = false;
        draft.branch = None;
        draft.worktree_path = None;
        draft.start_from_origin = false;
        self.layout.selected_project_id =
            Some(draft.project_id.clone()).filter(|id| !id.is_empty());
        let draft_id = draft.draft_id.clone();
        self.drafts.unmap(&draft_id);
        if on_agent {
            self.drafts.map(&key, &draft_id);
        }
        cx.notify();
    }

    /// Takes the open General draft as far as its machine allows now: onto the fleet's agent once
    /// Orbit named it, and into the machine's General project once it is connected. Runs after
    /// every change to the fleet or a connection, and starts no connection of its own.
    pub(super) fn advance_draft_machine(&mut self, cx: &mut Context<'_, Self>) {
        self.settle_unproven_project();
        self.settle_awaited_agent(cx);
        self.find_draft_general(cx);
        self.sync_machine_picker(cx);
    }

    /// The machine of an unproven project draft said which project is General. If it is this one,
    /// the draft is a General draft like any other fresh one, and goes to the fleet's agent.
    fn settle_unproven_project(&mut self) {
        let Some(draft) = self
            .draft
            .as_ref()
            .filter(|draft| draft.unproven_project && !draft.launching)
        else {
            return;
        };
        let environment = self.linked_environment_of_draft(draft);
        let environment = environment.as_deref();
        // Its own row says where the project is; without it nothing is settled.
        if !self.general_is_known(environment)
            || self.project_on(environment, &draft.project_id).is_none()
        {
            return;
        }
        let general = self.is_general_project(environment, &draft.project_id);
        if let Some(draft) = self.draft.as_mut() {
            draft.unproven_project = false;
            draft.awaits_fleet |= general;
        }
    }

    /// A General draft opened before Orbit answered moves to the agent Orbit names. Files it
    /// already uploaded to the primary connection come along marked: the agent does not know them.
    fn settle_awaited_agent(&mut self, cx: &mut Context<'_, Self>) {
        if self.orbit.fleet_pending {
            return;
        }
        let Some(draft) = self
            .draft
            .as_mut()
            .filter(|draft| draft.awaits_fleet && !draft.launching)
        else {
            return;
        };
        draft.awaits_fleet = false;
        let Some(agent) = self.agent_machine() else {
            return;
        };
        let server_id = agent.server_id.clone();
        self.put_draft_on(agent, cx);
        self.connect_for_draft(&server_id, cx);
        self.sync_chat(cx);
    }

    /// Gives the open draft its machine's General project: the listed one, else the one the
    /// machine makes (`projects.ensureScratch`).
    fn find_draft_general(&mut self, cx: &mut Context<'_, Self>) {
        let Some(machine) = self
            .draft
            .as_ref()
            .filter(|draft| !draft.launching)
            .and_then(|draft| draft.machine.clone())
        else {
            return;
        };
        let state = self.machine_state(&machine.server_id);
        if state != MachineState::Ready {
            if !state.selectable() {
                self.show_machine_problem(machine_problem(&machine.label, state), cx);
            }
            return;
        }
        self.clear_machine_problem(cx);
        let Some(draft) = self.draft.as_ref() else {
            return;
        };
        let environment = self.linked_environment_of_draft(draft);
        if let Some(project_id) = self.general_project_on(environment.as_deref()) {
            if draft.project_id != project_id {
                let (draft_id, pick) = (draft.draft_id.clone(), draft.machine_pick);
                self.set_draft_general(&draft_id, pick, project_id, environment.as_deref(), cx);
            }
            return;
        }
        if !draft.project_id.is_empty() || draft.scratch_requested {
            return;
        }
        let Some(connection) = self.connection_for_draft(draft) else {
            return;
        };
        let (draft_id, pick) = (draft.draft_id.clone(), draft.machine_pick);
        let generation = self.connection_gen;
        if let Some(draft) = self.draft.as_mut() {
            draft.scratch_requested = true;
        }
        cx.spawn(async move |this, cx| {
            let result = ensure_scratch(&connection).await;
            let _ = this.update(cx, |app, cx| {
                // A connection replaced since ended this lookup; the waiters still end with it.
                if app.connection_gen == generation {
                    match result {
                        Ok(project_id) => {
                            app.record_scratch(project_id.clone(), environment.clone());
                            app.set_draft_general(
                                &draft_id,
                                pick,
                                project_id,
                                environment.as_deref(),
                                cx,
                            );
                        }
                        Err(_) => app.general_not_found(&draft_id, pick, cx),
                    }
                }
                app.scratch_waiters
                    .retain(|(waiting, _)| *waiting != draft_id);
            });
        })
        .detach();
    }

    /// The draft `draft_id`, open or parked, while it still is on the machine of pick `pick`.
    fn picked_draft(&mut self, draft_id: &str, pick: u64) -> Option<&mut DraftThreadState> {
        match self.draft.as_mut().filter(|d| d.draft_id == draft_id) {
            Some(open) => Some(open),
            None => self.drafts.get_mut(draft_id),
        }
        .filter(|draft| draft.machine_pick == pick)
    }

    /// Puts General project `project_id` of `environment` behind the draft that asked for it,
    /// unless another machine was picked since.
    fn set_draft_general(
        &mut self,
        draft_id: &str,
        pick: u64,
        project_id: String,
        environment: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) {
        let model = self.project_model(&project_id, environment);
        let Some(draft) = self.picked_draft(draft_id, pick) else {
            return;
        };
        draft.scratch_requested = false;
        draft.project_id = project_id.clone();
        if draft.model_slug.is_none()
            && let Some((instance, model, options)) = model
        {
            draft.model_instance_id = instance;
            draft.model_slug = model;
            draft.model_options = options;
        }
        if self.draft.as_ref().is_some_and(|d| d.draft_id == draft_id) {
            self.layout.selected_project_id = Some(project_id);
            self.sync_chat(cx);
            cx.notify();
        }
    }

    /// The machine did not give a General project. The draft stays there: Send asks again.
    fn general_not_found(&mut self, draft_id: &str, pick: u64, cx: &mut Context<'_, Self>) {
        let Some(draft) = self.picked_draft(draft_id, pick) else {
            return;
        };
        draft.scratch_requested = false;
        let label = draft.machine.as_ref().map(|m| m.label.clone());
        if self.draft.as_ref().is_some_and(|d| d.draft_id == draft_id)
            && let Some(label) = label
        {
            self.chat.update(cx, |chat, cx| {
                chat.set_error(
                    Some(format!(
                        "Couldn’t open General on {label}. Send to try again, or choose another machine."
                    )),
                    cx,
                );
            });
        }
    }

    /// Shows why the draft's machine can't start a thread, until the machine can or another is
    /// picked. Shown once: a problem the user dismissed stays away while nothing changed.
    fn show_machine_problem(&mut self, problem: String, cx: &mut Context<'_, Self>) {
        if self.machine_problem.as_ref() == Some(&problem) {
            return;
        }
        self.chat
            .update(cx, |chat, cx| chat.set_error(Some(problem.clone()), cx));
        self.machine_problem = Some(problem);
    }

    fn clear_machine_problem(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(problem) = self.machine_problem.take() {
            self.chat
                .update(cx, |chat, cx| chat.clear_error(&problem, cx));
        }
    }

    /// Where `draft` launches, checked at the moment of the launch: its own machine, connected
    /// and still one Orbit offers, or an error that names the machine. Never another one.
    pub(super) fn draft_launch_target(
        &self,
        draft: &DraftThreadState,
    ) -> Result<LaunchTarget, String> {
        if draft.awaits_fleet && self.orbit.fleet_pending {
            return Err(
                "Orbit has not said which machine runs new threads yet. Try again in a moment, or \
                 choose a machine."
                    .to_owned(),
            );
        }
        let environment = self.linked_environment_of_draft(draft);
        let connection = self.connection_for_draft(draft);
        if let Some(machine) = &draft.machine {
            let state = self.machine_state(&machine.server_id);
            return match connection.filter(|_| state == MachineState::Ready) {
                Some(connection) => Ok(LaunchTarget {
                    environment,
                    connection,
                }),
                None => Err(machine_problem(&machine.label, state)),
            };
        }
        // A project draft waits for its own machine, never for another one that is there.
        if let (Some(home), Some(home_id)) = (&draft.home, &environment)
            && (connection.is_none() || self.connection_state(home_id) == MachineState::TurnedOff)
        {
            return Err(machine_problem(&home.label, self.connection_state(home_id)));
        }
        // Settled as soon as its machine says which project is General.
        if draft.unproven_project {
            let label = draft.home.as_ref().map_or_else(
                || self.primary_environment_label(),
                |home| home.label.clone(),
            );
            return Err(machine_problem(&label, MachineState::Connecting));
        }
        connection
            .map(|connection| LaunchTarget {
                environment,
                connection,
            })
            .ok_or_else(|| {
                "Not connected to a conn-server. Open Settings → Connections to connect.".to_owned()
            })
    }

    /// The composer's machine picker for the open draft. Without a fleet agent there is nothing
    /// to choose: General stays on the primary connection.
    fn machine_picker(&self) -> Option<MachinePicker> {
        let draft = self.draft.as_ref()?;
        let undecided = draft.awaits_fleet && self.orbit.fleet_pending;
        if draft.machine.is_none() && self.agent_machine().is_none() && !undecided {
            return None;
        }
        if undecided {
            let primary = self.primary_environment_id();
            return Some(MachinePicker {
                selected: String::new(),
                label: "Waiting for Orbit".to_owned(),
                icon: "superhero/server.svg",
                state: MachineState::Ready,
                choices: vec![MachineChoice {
                    label: self.primary_environment_label(),
                    icon: self.primary_machine_icon(),
                    state: self.machine_state(&primary),
                    server_id: primary,
                }],
            });
        }
        let environment = self.linked_environment_of_draft(draft);
        let selected = environment
            .clone()
            .unwrap_or_else(|| self.primary_environment_id());
        let icon = |server_id: &str| {
            if server_id == self.primary_environment_id() {
                self.primary_machine_icon()
            } else {
                self.linked.machine_icon(server_id)
            }
        };
        let label = self
            .fleet_node(&selected)
            .map(|node| node.label.clone())
            .or_else(|| {
                let machine = draft.machine.as_ref().or(draft.home.as_ref())?;
                Some(machine.label.clone())
            })
            .unwrap_or_else(|| match &environment {
                Some(environment) => self.linked_environment_label(environment),
                None => self.primary_environment_label(),
            });
        // A project can live on an Instance, which the fleet's Nodes do not list.
        let state = if draft.machine.is_some() || self.fleet_node(&selected).is_some() {
            self.machine_state(&selected)
        } else {
            self.connection_state(&selected)
        };
        let choices = self
            .orbit
            .fleet
            .nodes
            .iter()
            .map(|node| MachineChoice {
                server_id: node.server_id.clone(),
                label: node.label.clone(),
                icon: icon(&node.server_id),
                state: self.machine_state(&node.server_id),
            })
            .collect();
        Some(MachinePicker {
            icon: icon(&selected),
            selected,
            label,
            state,
            choices,
        })
    }

    pub(super) fn sync_machine_picker(&self, cx: &mut Context<'_, Self>) {
        let picker = self.machine_picker();
        self.chat
            .update(cx, |chat, cx| chat.set_machine_picker(picker, cx));
    }
}

/// Asks `connection`'s server for its General project (`projects.ensureScratch`).
pub(super) async fn ensure_scratch(
    connection: &Connection,
) -> Result<String, conn_client::ClientError> {
    use conn_contract::rpc::projects::ensure_scratch;
    connection
        .call::<ensure_scratch::Payload, ensure_scratch::Success>(
            "projects.ensureScratch",
            &conn_contract::ServerProbePayload {},
        )
        .await
        .map(|project| project.project_id)
}

#[cfg(test)]
mod tests {
    use super::redact_credentials;

    #[test]
    fn credentials_a_server_quotes_are_masked() {
        for (text, masked) in [
            (
                "401 for Bearer synthetic-abc.def, retry",
                "401 for Bearer <redacted>, retry",
            ),
            (
                r#"{"access_token":"synthetic-1","detail":"refused"}"#,
                r#"{"access_token":"<redacted>","detail":"refused"}"#,
            ),
            (
                "Authorization: Bearer synthetic-2 was refused",
                "Authorization: Bearer <redacted> was refused",
            ),
            (
                "GET http://user:synthetic-3@node:3773/pair#token=synthetic-4",
                "GET http://<redacted>@node:3773/pair#token=<redacted>",
            ),
        ] {
            assert_eq!(redact_credentials(text), masked);
        }
        let plain = "The model claude-opus is not enabled on this server.";
        assert_eq!(redact_credentials(plain), plain);
    }
}
