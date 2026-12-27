//! Fill missing task receipts without paging the visible conversation.

use conn_contract::OrchestrationV2ThreadHistoryPage;
use gpui_kit::{Context, Task};

use super::ConnMacApp;

#[derive(Clone, Debug, PartialEq, Eq)]
struct HistoryRequest {
    environment: String,
    thread: String,
    generation: u64,
    snapshot: String,
}

#[derive(Debug)]
pub(crate) struct TaskHistoryRead {
    request: HistoryRequest,
    cursor: String,
    _reader: Task<()>,
}

impl ConnMacApp {
    fn details_history_request(&self) -> Option<(HistoryRequest, &str)> {
        if !self.thread_details.open || self.draft.is_some() {
            return None;
        }
        let state = self.selected_timeline()?;
        let id = &state.thread_id;
        if state.sequence.is_none() || state.deleted || !self.thread_connected(id) {
            return None;
        }
        let (snapshot, next) = state.task_links.next_page()?;
        Some((
            HistoryRequest {
                environment: self.thread_env(id)?.to_owned(),
                thread: id.to_owned(),
                generation: self.connection_gen,
                snapshot: snapshot.to_owned(),
            },
            next,
        ))
    }

    pub(super) fn can_load_task_links(&self) -> bool {
        self.details_history_request().is_some()
    }

    /// Rendering or switching threads can cancel a read, but never starts one.
    pub(super) fn sync_details_task_history(&mut self) {
        if let Some(read) = &self.thread_details.task_history
            && self
                .details_history_request()
                .is_none_or(|(request, cursor)| request != read.request || cursor != read.cursor)
        {
            self.thread_details.task_history = None;
        }
    }

    pub(crate) fn load_older_task_links(&mut self, cx: &mut Context<'_, Self>) {
        if self.thread_details.task_history.is_some() {
            return;
        }
        let Some((request, next)) = self.details_history_request() else {
            return;
        };
        let Some(connection) = self.connection_for_thread(&request.thread) else {
            return;
        };
        let cursor = next.to_owned();
        let target = request.clone();
        let after = cursor.clone();
        let reader = cx.spawn(async move |this, cx| {
            let result = connection
                .fetch_thread_history_page(&target.thread, &after)
                .await;
            let _ = this.update(cx, |app, cx| {
                app.thread_details.task_history = None;
                match result {
                    Ok(page) => app.apply_details_history_page(&target, &after, page, cx),
                    Err(error) => {
                        eprintln!("thread details: could not load older task links: {error}")
                    }
                }
                cx.notify();
            });
        });
        self.thread_details.task_history = Some(TaskHistoryRead {
            request,
            cursor,
            _reader: reader,
        });
        cx.notify();
    }

    fn apply_details_history_page(
        &mut self,
        target: &HistoryRequest,
        cursor: &str,
        page: OrchestrationV2ThreadHistoryPage,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some((current, next)) = self.details_history_request()
            && &current == target
            && next == cursor
            && let Some(state) = self.thread_mut(&target.thread)
            && state.task_links.apply_page(&target.snapshot, cursor, page)
        {
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_tests::{
        details_tasks::{THREAD, receipt, snapshot},
        mount_app,
    };
    use gpui_kit::TestAppContext;
    use serde_json::json;

    #[gpui_kit::test]
    fn delayed_task_page_only_updates_its_request(cx: &mut TestAppContext) {
        let (_, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let mut state = conn_state::ThreadState::new(THREAD);
                state.apply(
                    conn_contract::from_json(snapshot(Some("recent"), false)).expect("snapshot"),
                );
                app.set_thread_for_test(THREAD.into(), state, cx);
                app.server_url = Some("server-a".to_owned());
                app.status = Some(conn_client::ConnectionStatus::Connected);
                app.thread_details.open = true;
                let (request, _) = app.details_history_request().expect("pending history");
                let page = conn_contract::from_json::<OrchestrationV2ThreadHistoryPage>(json!({
                "snapshotSequence":42,"items":[receipt()],"hasMoreHistory":false, "nextCursor":null
            })).expect("history page");
                for (late, cursor) in [
                    (
                        HistoryRequest {
                            environment: "server-b".into(),
                            ..request.clone()
                        },
                        "recent",
                    ),
                    (
                        HistoryRequest {
                            thread: "another-thread".into(),
                            ..request.clone()
                        },
                        "recent",
                    ),
                    (
                        HistoryRequest {
                            generation: request.generation + 1,
                            ..request.clone()
                        },
                        "recent",
                    ),
                    (
                        HistoryRequest {
                            snapshot: "older".into(),
                            ..request.clone()
                        },
                        "recent",
                    ),
                    (request.clone(), "already-applied"),
                ] {
                    app.apply_details_history_page(&late, cursor, page.clone(), cx);
                    let links = &app.selected_timeline().expect("current thread").task_links;
                    assert!(links.links.is_empty());
                    assert_eq!(links.next_page(), Some(("recent", "recent")));
                }
                app.apply_details_history_page(&request, "recent", page, cx);
                let links = &app.selected_timeline().expect("current thread").task_links;
                assert!(links.links.contains_key(&482));
                assert!(links.next_page().is_none());
            })
        });
    }
}
