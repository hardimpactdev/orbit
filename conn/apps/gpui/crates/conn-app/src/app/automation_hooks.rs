//! Hooks for the `automation` feature: browser inspection, state dumps and scripted navigation.

use conn_state::PanelSurface;
use gpui_kit::{App, Context, Window};

use super::ConnMacApp;

impl ConnMacApp {
    pub(crate) fn active_draft_id(&self) -> Option<&str> {
        self.draft.as_ref().map(|d| d.draft_id.as_str())
    }

    /// Diagnostic state of the shown thread's browser tab.
    pub(crate) fn browser_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<serde_json::Value, String> {
        let id = self.thread_browser();
        self.right_panel
            .update(cx, |panel, cx| panel.browser_state(id, window, cx))
    }

    /// The shown thread's browser tab's page title.
    pub(crate) fn browser_title(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        let id = self.thread_browser();
        self.right_panel
            .update(cx, |panel, cx| panel.browser_title(id, window, cx))
    }

    pub(crate) fn browser_preview_eval(
        &mut self,
        expression: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        let id = self.thread_browser();
        self.right_panel.update(cx, |panel, cx| {
            panel.browser_preview_eval(id, expression, window, cx)
        })
    }

    pub(crate) fn browser_preview_call(
        &mut self,
        op: &str,
        params: &serde_json::Value,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        let id = self.thread_browser();
        self.right_panel.update(cx, |panel, cx| {
            panel.browser_preview_call(id, op, params, window, cx)
        })
    }

    pub(crate) fn browser_screenshot(
        &mut self,
        path: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<serde_json::Value, String> {
        let id = self.thread_browser();
        self.right_panel.update(cx, |panel, cx| {
            panel.browser_screenshot(id, path, window, cx)
        })
    }

    /// State read-out for the automation hook.
    pub(crate) fn automation_dump(&self, cx: &App) -> serde_json::Value {
        let timeline = self.selected_timeline().map(|t| {
            serde_json::json!({
                "working": t.working,
                "synchronized": t.synchronized,
                "entryCount": t.entries.len(),
                "messageIds": t.entries.iter().filter(|entry|matches!(entry,conn_state::TimelineEntry::User{..}|conn_state::TimelineEntry::Assistant{..})).map(conn_state::TimelineEntry::id).collect::<Vec<_>>(),
                "entries": t.entries.iter().take(20).map(|e| format!("{e:?}").chars().take(120).collect::<String>()).collect::<Vec<_>>(),
            })
        });
        let chat = self.chat.read(cx);
        let chat_metrics = chat.timeline_metrics();
        // The question card the chat shows now: request entry, questions and option labels.
        let questions = chat.shown_question().map(|(id, questions)| {
            serde_json::json!([{
                "id": id,
                "questions": questions.iter().map(|q| serde_json::json!({
                    "question": q.question,
                    "options": q.options.iter().map(|o| &o.label).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            }])
        });
        let messages: Vec<&str> = self.selected_timeline().map_or_else(Vec::new, |t| {
            t.entries
                .iter()
                .filter_map(|entry| match entry {
                    conn_state::TimelineEntry::User { text, .. } => Some(text.as_str()),
                    conn_state::TimelineEntry::Assistant { markdown, .. } => {
                        Some(markdown.as_str())
                    }
                    _ => None,
                })
                .collect()
        });
        let sync: serde_json::Map<String, serde_json::Value> = self
            .coverage()
            .into_iter()
            .map(|(env, c)| {
                (
                    env,
                    serde_json::json!({
                        "subscribed": c.subscribed,
                        "active": c.active,
                        "idle": c.idle,
                        "lingering": c.lingering,
                        "catchingUp": c.catching_up,
                    }),
                )
            })
            .collect();
        serde_json::json!({
            "questions": questions,
            "messages": messages,
            "composerText": chat.composer_text(cx),
            "sync": sync,
            "theme": self.theme_id(),
            "live": self.connection().is_some(),
            "serverUrl": self.server_url,
            "status": self.connection_status().map(|s| format!("{s:?}")),
            "projects": self.shell().projects.iter().map(|p| &p.title).collect::<Vec<_>>(),
            "threads": self.shell.threads.iter().map(|t| serde_json::json!({"id": t.id, "title": t.title, "activity": format!("{:?}", self.shell.activity(&t.id))})).collect::<Vec<_>>(),
            "activeThreads": self.shell.top_level_active_threads().map(|t| serde_json::json!({"id": t.id, "title": t.title, "projectId": t.project_id, "activity": format!("{:?}", self.shell.activity(&t.id))})).collect::<Vec<_>>(),
            "settledCount": self.shell.top_level_settled_threads().len(),
            "selected": self.layout.selected_thread_id,
            "draft": self.draft.as_ref().map(|d| serde_json::json!({
                "projectId": d.project_id,
                "machine": d.machine.as_ref().map(|m| &m.server_id),
                "useWorktree": d.use_worktree,
                "runtimeMode": d.runtime_mode,
                "interactionMode": d.interaction_mode,
                "launching": d.launching,
            })),
            "sidebarOpen": self.layout.sidebar_open,
            "rightPanel": self.layout.right_panel_open.then(|| format!("{:?}", self.layout.right_panel_tab)),
            "timeline": timeline,
            // The Tasks panel's read-only agent page: its own machine and thread, the messages
            // it draws, and the terminal error it ended with.
            "taskAgent": self.task_agent_snapshot(cx),
            "chatMetrics": chat_metrics,
            "palette": self.command_palette.is_some(),
            "settings": self.settings_modal.is_some(),
            "imageViewer": self.image_viewer.is_some(),
            "diagramViewer": self.diagram_viewer.as_ref().map(|viewer| {
                let viewer = viewer.read(cx);
                serde_json::json!({"block": viewer.block().block_id, "zoom": viewer.zoom()})
            }),
        })
    }

    /// Automation-only: seeds a synthetic large multi-turn thread in memory to benchmark
    /// virtualized list rendering, lazy Markdown parsing, and TOC navigation.
    pub(crate) fn automation_seed_big_thread(
        &mut self,
        turns: usize,
        cx: &mut Context<'_, Self>,
    ) -> serde_json::Value {
        use conn_state::{
            EntryTiming, ItemStatus, RunTiming, ThreadState, TimelineEntry, TurnCheckpointSummary,
        };

        let turns = turns.clamp(2, 500);
        let thread_id = format!("big-thread-{turns}");
        let mut state = ThreadState::new(thread_id.clone());
        state.synchronized = true;

        let topics = [
            "Audit virtualized timeline scrolling in GPUI",
            "Inspect Antigravity compact snapshot hydration",
            "Refactor Orbit Hub async pairing flow",
            "Verify Dark Ocean vibrancy shell tokens",
            "Optimize markdown code block syntax highlighting",
            "Check WebSocket 512 MiB frame limit",
            "Profile thread switch latency across large histories",
            "Add side message TOC navigator with hover preview",
        ];

        for turn in 1..=turns {
            let topic = topics[(turn - 1) % topics.len()];
            let run_id = format!("big-run-{turn}");
            let start_ms = 1_700_000_000_000_i64 + (turn as i64) * 15_000;
            state.run_timings.insert(
                run_id.clone(),
                RunTiming {
                    started_at_ms: Some(start_ms),
                    completed_at_ms: Some(start_ms + 4_200),
                },
            );

            // The first turn has a word longer than a narrow thread is wide.
            let long_word = if turn == 1 {
                " Also wrap conn_app::chat::render::an_identifier_far_longer_than_a_narrow_thread_is_wide."
            } else {
                ""
            };
            state.entries.push(TimelineEntry::User {
                id: format!("big-u-{turn}"),
                text: format!("Turn #{turn}: {topic} and verify edge cases.{long_word}"),
                created_by_agent: false,
                sender: None,
                created_at: None,
                attachments: Vec::new(),
                is_steer: false,
                review_comments: Vec::new(),
                run_id: None,
            });

            // Simulate realistic agent work (thinking + 3 tools) per turn.
            let think_id = format!("big-th-{turn}");
            state.entries.push(TimelineEntry::Thinking {
                id: think_id.clone(),
                text: format!("Analyzing turn #{turn} requirements for {topic}."),
                streaming: false,
            });
            state.entry_timings.insert(
                think_id,
                EntryTiming {
                    run_id: Some(run_id.clone()),
                    started_at_ms: Some(start_ms),
                    completed_at_ms: Some(start_ms + 900),
                },
            );

            for step in 1..=3 {
                let tool_id = format!("big-tool-{turn}-{step}");
                let failed = turn % 19 == 0 && step == 2;
                state.entries.push(TimelineEntry::Tool {
                    id: tool_id.clone(),
                    kind: match step {
                        1 => "file_read",
                        2 => "command",
                        _ => "file_change",
                    }
                    .to_owned(),
                    title: match step {
                        1 => format!("Read crates/conn-app/src/chat/mod.rs (turn {turn})"),
                        2 => format!("Run cargo test -p conn-app -- turn_{turn}"),
                        _ => format!("Edit crates/conn-app/src/chat/cache.rs (turn {turn})"),
                    },
                    detail: Some(format!(
                        "Simulated tool output for turn {turn} step {step}.\nAll checks completed."
                    )),
                    status: if failed {
                        ItemStatus::Failed
                    } else {
                        ItemStatus::Completed
                    },
                    output_omitted: false,
                });
                state.entry_timings.insert(
                    tool_id,
                    EntryTiming {
                        run_id: Some(run_id.clone()),
                        started_at_ms: Some(start_ms + (step as i64) * 900),
                        completed_at_ms: Some(start_ms + (step as i64) * 900 + 800),
                    },
                );
            }

            let asst_id = format!("big-a-{turn}");
            state.entries.push(TimelineEntry::Assistant {
                id: asst_id.clone(),
                markdown: format!(
                    "### Turn #{turn} Summary — {topic}\n\n\
                     Completed the update cleanly with lazy Markdown parsing and virtualized list rows.\n\n\
                     ```rust\n\
                     pub fn handle_turn_{turn}(items: usize, lane_width_px: f32) -> usize {{\n\
                         items.saturating_sub(1)\n\
                     }}\n\
                     ```\n\n\
                     - Verified **zero eager parse** for offscreen rows.\n\
                     - Checked `ListState::splice` anchor stability."
                ),
                streaming: false,
                created_at: None,
                run_id: Some(run_id.clone()),
                status: conn_state::ItemStatus::Completed,
            });
            state.entry_timings.insert(
                asst_id,
                EntryTiming {
                    run_id: Some(run_id.clone()),
                    started_at_ms: Some(start_ms + 3_500),
                    completed_at_ms: Some(start_ms + 4_200),
                },
            );

            if turn % 5 == 0 {
                state.turn_checkpoints.insert(
                    run_id.clone(),
                    TurnCheckpointSummary {
                        run_id,
                        app_run_ordinal: Some(turn as i64),
                        file_count: 2 + (turn % 4),
                        additions: (18 + turn) as i64,
                        deletions: (4 + (turn % 7)) as i64,
                        files: Vec::new(),
                    },
                );
            }
        }

        let entry_count = state.entries.len();
        // A sidebar row with a long title, so the header shows how a title truncates.
        if let Some(mut row) = self.shell.threads.first().cloned() {
            row.id.clone_from(&thread_id);
            row.title = format!(
                "Big thread with {turns} turns: virtualized timeline, Markdown, code and tools"
            );
            let mut shell = std::mem::take(&mut self.shell);
            shell.threads.retain(|thread| thread.id != thread_id);
            shell.threads.insert(0, row);
            self.set_shell(
                conn_state::ShellState::from_parts(
                    shell.projects,
                    shell.threads,
                    shell.archived_threads,
                    shell.sequence,
                ),
                cx,
            );
        }
        self.insert_local_thread(thread_id.clone(), state);
        self.layout.selected_thread_id = Some(thread_id.clone());
        self.park_active_draft();

        let t0 = std::time::Instant::now();
        self.sync_chat(cx);
        let sync_ms = t0.elapsed().as_secs_f64() * 1000.0;
        cx.notify();

        let metrics = self.chat.read(cx).timeline_metrics();
        serde_json::json!({
            "threadId": thread_id,
            "turns": turns,
            "entryCount": entry_count,
            "syncMs": (sync_ms * 100.0).round() / 100.0,
            "chatMetrics": metrics,
        })
    }

    /// Automation-only: pins/unpins the chat TOC popover.
    pub(crate) fn automation_set_toc_open(
        &mut self,
        open: bool,
        cx: &mut Context<'_, Self>,
    ) -> serde_json::Value {
        self.chat
            .update(cx, |chat, cx| chat.set_toc_pinned(open, cx));
        serde_json::to_value(self.chat.read(cx).timeline_metrics())
            .unwrap_or(serde_json::Value::Null)
    }

    /// Automation-only: jumps the chat timeline to 1-based user turn `turn`.
    pub(crate) fn automation_toc_jump(
        &mut self,
        turn: usize,
        cx: &mut Context<'_, Self>,
    ) -> Result<serde_json::Value, String> {
        let item_index = self
            .chat
            .update(cx, |chat, cx| chat.jump_to_toc_turn(turn, cx))?;
        Ok(serde_json::json!({
            "turn": turn,
            "itemIndex": item_index,
            "chatMetrics": self.chat.read(cx).timeline_metrics(),
        }))
    }

    /// Automation-only: the chat items painted from the top of the viewport.
    pub(crate) fn automation_painted(&self, cx: &App) -> serde_json::Value {
        self.chat.read(cx).painted_items()
    }

    /// Automation-only: jumps the chat timeline back to the live tail.
    pub(crate) fn automation_scroll_latest(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> serde_json::Value {
        self.chat.update(cx, |chat, cx| chat.scroll_to_latest(cx));
        serde_json::to_value(self.chat.read(cx).timeline_metrics())
            .unwrap_or(serde_json::Value::Null)
    }

    /// Selects a thread by id or by title (first match) for the automation hook.
    pub(crate) fn automation_select(
        &mut self,
        id: &str,
        title: &str,
        cx: &mut Context<'_, Self>,
    ) -> Result<serde_json::Value, String> {
        let found = self
            .shell
            .threads
            .iter()
            .chain(self.shell.archived_threads.iter())
            .find(|t| (!id.is_empty() && t.id == id) || (!title.is_empty() && t.title == title))
            .map(|t| t.id.clone())
            .ok_or_else(|| format!("no thread with id `{id}` or title `{title}`"))?;
        self.select_thread(found.clone(), cx);
        Ok(serde_json::json!(found))
    }

    /// The shown thread's browser tab for the automation hook: the active one, else the one it
    /// showed last. None when this thread has no browser tab, whatever other threads hold.
    pub(super) fn thread_browser(&self) -> Option<conn_state::BrowserTabId> {
        match self.right_panel_tabs.active() {
            Some(PanelSurface::Browser(id)) => Some(*id),
            _ => self.right_panel_tabs.last_browser(),
        }
    }

    /// Connects a saved Orbit session as the primary server through `connect_orbit_target`,
    /// exercising the production late-connect primary startup path after launching with no
    /// startup server.
    /// Connects to a disposable dev server for a script (`connect-dev-server`). The bearer comes
    /// from a file so it stays out of the request and the logs. Nothing is saved: the next launch
    /// connects to nothing until a script asks again.
    pub(crate) fn automation_connect_dev_server(
        &mut self,
        url: &str,
        token_file: &str,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), String> {
        let http_base_url =
            url::Url::parse(url.trim()).map_err(|e| format!("Invalid dev server URL: {e}"))?;
        let bearer = std::fs::read_to_string(token_file)
            .map_err(|e| format!("Unreadable token_file: {e}"))?
            .trim()
            .to_owned();
        if bearer.is_empty() {
            return Err("token_file is empty".to_owned());
        }
        let label = http_base_url
            .port()
            .map(|port| format!("dev server :{port}"))
            .or_else(|| Some("dev server".to_owned()));
        self.connect_to_server_config(
            conn_client::ServerConfig {
                http_base_url,
                credential: conn_client::Credential::Bearer(bearer),
            },
            None,
            label,
            false,
            cx,
        );
        Ok(())
    }

    pub(crate) fn automation_connect_primary(
        &mut self,
        id: &str,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), String> {
        if !self.orbit.sessions.sessions.contains_key(id) {
            let mut loaded = conn_desktop::orbit::OrbitSessionStore::load_default();
            let session = loaded
                .sessions
                .remove(id)
                .ok_or_else(|| format!("Missing saved environment {id}"))?;
            self.orbit.sessions.sessions.insert(id.to_owned(), session);
        }
        self.connect_orbit_target(id.to_owned(), cx);
        Ok(())
    }

    pub(crate) fn spike_files_state(&self, window: &Window, cx: &App) -> serde_json::Value {
        let mut state = self.right_panel.read(cx).spike_files_state(window, cx);
        if let PanelSurface::File(path) = self.right_panel.read(cx).displayed_surface(
            self.right_panel_surface(),
            &self.visible_right_panel_tabs(),
            cx,
        ) {
            state["displayedTab"] = path.into();
        }
        state["composerFocused"] = self.chat.read(cx).spike_input_focused(window, cx).into();
        state
    }
}
