//! The Orbit Hub's thread filings over HTTP, for `/mcp` (`conn_mcp::ThreadFilings`):
//!
//! - `GET /api/v1/conn/environments/{environment}/thread-filings` lists the environment's
//!   filings, once per `conn_thread_list` or `conn_thread_read`;
//! - `PUT .../thread-filings/{thread}` with `{"project_id": n}` files or moves a thread;
//! - `DELETE .../thread-filings/{thread}` unfiles it.
//!
//! It also sets the thread that owns an Orbit task (`PATCH /api/v1/tasks/{task}`).
//!
//! Requests go through [`crate::orbit_link::send_json`]: `laravel::http::client::Client`,
//! trusting the OS/Orbit CA store natively, with a bounded response body. Orbit knows this
//! machine by its WireGuard address, so a request carries no credential. The Hub address
//! is chosen as for the other Hub calls (`ORBIT_HUB_URL`, else `https://hub.orbit`).
//!
//! The Hub is asked only once Orbit serves this server: a configured Hub address, or
//! Orbit's live registration session. Otherwise every call fails as unavailable at
//! once, so a server outside Orbit never waits on an address it cannot reach. A filing is a
//! label only; nothing here changes a thread.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use conn_contract::ThreadOrbitTask;
use conn_engine::BoxFuture;
use conn_mcp::{
    FilingError, OrbitProject, OwnedTask, TaskOwner, TaskOwnerError, ThreadFiling, ThreadFilings,
};
use conn_support::ids::encode_component as encode;
use serde_json::{Value, json};

use crate::services::http_client::Method;

/// Whether Orbit has registered this server ([`crate::auth::AuthStore::orbit_registered`]). Read again
/// until it is true, since registration can finish after the server starts.
pub type Registered =
    Arc<dyn Fn() -> Result<bool, crate::auth::AuthError> + std::marker::Send + Sync>;

/// The registered check for a server whose sessions live in `auth`.
pub fn registered_by(auth: Arc<crate::auth::AuthStore>) -> Registered {
    Arc::new(move || auth.orbit_registered())
}

/// How long a list may take: it runs inside every thread list and read.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a filing write may take.
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// One HTTP request: `(method, url, JSON body, timeout)` to `(status, body)`, or `Err` when
/// the Hub could not be reached. [`crate::orbit_link::send_json`] in a server.
pub type Send = Arc<
    dyn Fn(
            Method,
            String,
            Option<String>,
            Duration,
        ) -> BoxFuture<'static, Result<(u16, String), String>>
        + std::marker::Send
        + Sync,
>;

/// The Hub's filings for this server.
pub struct HubFilings {
    base: String,
    send: Send,
    /// Orbit serves this server: set from the start when the Hub address is configured,
    /// else once the registration session is seen.
    serving: AtomicBool,
    registered: Option<Registered>,
}

impl std::fmt::Debug for HubFilings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubFilings")
            .field("base", &self.base)
            .field("serving", &self.serving)
            .finish_non_exhaustive()
    }
}

impl HubFilings {
    /// Filings at `hub_url` through `send`. `registered` says whether Orbit has registered
    /// this server; `None` means Orbit serves it from the start.
    pub fn new(hub_url: &str, send: Send, registered: Option<Registered>) -> Self {
        Self {
            base: hub_url.trim_end_matches('/').to_owned(),
            send,
            serving: AtomicBool::new(registered.is_none()),
            registered,
        }
    }

    /// This server's filings, over HTTP.
    pub fn for_server(registered: Registered) -> Self {
        Self::at(crate::orbit_link::configured_hub(), registered)
    }

    /// The filings at the `configured` Hub, else the default one.
    fn at(configured: Option<String>, registered: Registered) -> Self {
        let url = configured
            .clone()
            .unwrap_or_else(|| crate::orbit_link::DEFAULT_HUB_URL.to_owned());
        let send: Send = Arc::new(|method, url, body, timeout| {
            Box::pin(crate::orbit_link::send_json(method, url, body, timeout))
        });
        Self::new(&url, send, configured.is_none().then_some(registered))
    }

    /// Whether Orbit serves this server. The auth store is read off the runtime thread.
    async fn serving(&self) -> bool {
        if self.serving.load(Ordering::Relaxed) {
            return true;
        }
        let Some(registered) = self.registered.clone() else {
            return true;
        };
        let now = tokio::task::spawn_blocking(move || registered())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
        if now {
            self.serving.store(true, Ordering::Relaxed);
        }
        now
    }

    fn filings_url(&self, environment_id: &str) -> String {
        format!(
            "{}/api/v1/conn/environments/{}/thread-filings",
            self.base,
            encode(environment_id)
        )
    }

    /// One request; the `data` of a 2xx answer.
    async fn call(
        &self,
        method: Method,
        url: String,
        body: Option<String>,
        timeout: Duration,
    ) -> Result<Value, FilingError> {
        if !self.serving().await {
            return Err(FilingError::Unavailable);
        }
        let (status, text) = (self.send)(method, url, body, timeout)
            .await
            .map_err(|_| FilingError::Unavailable)?;
        match status {
            200..300 => {}
            401 | 403 => return Err(FilingError::Denied),
            404 => return Err(FilingError::UnknownEnvironment),
            400 | 422 => return Err(FilingError::Rejected),
            _ => return Err(FilingError::Unavailable),
        }
        let mut envelope: Value = serde_json::from_str(&text).map_err(|_| FilingError::Invalid)?;
        match envelope.get_mut("data") {
            Some(data) => Ok(data.take()),
            None => Err(FilingError::Invalid),
        }
    }

    /// One change of a task.
    async fn change_task(&self, task_id: i64, body: Value) -> Result<OwnedTask, TaskOwnerError> {
        if !self.serving().await {
            return Err(TaskOwnerError::Unavailable);
        }
        let url = format!("{}/api/v1/tasks/{task_id}", self.base);
        let (status, text) = (self.send)(Method::PATCH, url, Some(body.to_string()), WRITE_TIMEOUT)
            .await
            .map_err(|_| TaskOwnerError::Unavailable)?;
        let answer: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        match status {
            200..300 => owned_task(&answer["data"]).ok_or(TaskOwnerError::Invalid),
            401 | 403 => Err(TaskOwnerError::Denied),
            404 => Err(TaskOwnerError::UnknownTask),
            409 => Err(match answer["error"]["code"].as_str() {
                Some("tasks.owner_locked") => TaskOwnerError::Ended,
                Some("tasks.owner_busy") => TaskOwnerError::OwnerBusy,
                _ => TaskOwnerError::Rejected,
            }),
            400 | 422 => Err(TaskOwnerError::Rejected),
            _ => Err(TaskOwnerError::Unavailable),
        }
    }
}

/// The Hub's `Task` as its owner's `orbitTasks` shows it, until the Hub's next delivery. The
/// Hub's task has no queue or chain position.
fn owned_task(row: &Value) -> Option<OwnedTask> {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let project = &row["project"];
    let owner = &row["owner"];
    Some(OwnedTask {
        owner: match owner {
            Value::Null => None,
            owner => Some(TaskOwner {
                environment_id: text(&owner["environment_id"])?,
                thread_id: text(&owner["thread_id"])?,
            }),
        },
        task: ThreadOrbitTask {
            task_id: row["id"].as_i64()?,
            task_key: format!("{}-{}", project["code"].as_str()?, row["number"].as_i64()?),
            project_slug: text(&project["slug"])?,
            title: text(&row["title"])?,
            stage: text(&row["status"])?,
            gate: text(&row["manual_gate"]),
            queue_position: None,
            chain_index: None,
            chain_total: None,
            needs_attention: row["needs_attention"].as_bool()?,
            attention_reason: text(&row["attention"]["reason"]),
            pull_request_number: row["pull_request"]["number"].as_i64(),
            pull_request_url: text(&row["pull_request"]["url"]),
            updated_at: text(&row["updated_at"])?,
        },
    })
}

/// A `ConnThreadFiling` row, or `None` when it is not one.
fn filing(row: &Value) -> Option<ThreadFiling> {
    let project = &row["project"];
    let slug = project["slug"].as_str()?;
    Some(ThreadFiling {
        thread_id: row["thread_id"].as_str()?.to_owned(),
        project: OrbitProject {
            id: project["id"].as_i64().filter(|id| *id > 0)?,
            slug: slug.to_owned(),
        },
    })
}

impl ThreadFilings for HubFilings {
    fn list(
        &self,
        environment_id: String,
    ) -> BoxFuture<'_, Result<Vec<ThreadFiling>, FilingError>> {
        Box::pin(async move {
            let url = self.filings_url(&environment_id);
            let data = self.call(Method::GET, url, None, LIST_TIMEOUT).await?;
            let Value::Array(rows) = data else {
                return Err(FilingError::Invalid);
            };
            // A row this version cannot read hides only itself.
            Ok(rows
                .iter()
                .filter(|row| row["environment_id"] == environment_id.as_str())
                .filter_map(filing)
                .collect())
        })
    }

    fn put(
        &self,
        environment_id: String,
        thread_id: String,
        project_id: i64,
    ) -> BoxFuture<'_, Result<ThreadFiling, FilingError>> {
        Box::pin(async move {
            let url = format!(
                "{}/{}",
                self.filings_url(&environment_id),
                encode(&thread_id)
            );
            let body = json!({ "project_id": project_id }).to_string();
            let data = self
                .call(Method::PUT, url, Some(body), WRITE_TIMEOUT)
                .await?;
            filing(&data).ok_or(FilingError::Invalid)
        })
    }

    fn delete(
        &self,
        environment_id: String,
        thread_id: String,
    ) -> BoxFuture<'_, Result<bool, FilingError>> {
        Box::pin(async move {
            let url = format!(
                "{}/{}",
                self.filings_url(&environment_id),
                encode(&thread_id)
            );
            let data = self.call(Method::DELETE, url, None, WRITE_TIMEOUT).await?;
            data["removed"].as_bool().ok_or(FilingError::Invalid)
        })
    }

    fn set_task_owner(
        &self,
        task_id: i64,
        owner: TaskOwner,
    ) -> BoxFuture<'_, Result<OwnedTask, TaskOwnerError>> {
        let owner = json!({"environment_id": owner.environment_id, "thread_id": owner.thread_id});
        Box::pin(self.change_task(task_id, json!({ "owner": owner })))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    type Sent = Arc<Mutex<Vec<(String, String, Option<String>)>>>;

    /// A Hub that answers each request from `answer` and records what was sent.
    fn hub(
        answer: impl Fn(&str, &str) -> Result<(u16, Value), String> + std::marker::Send + Sync + 'static,
        registered: Option<Registered>,
    ) -> (HubFilings, Sent) {
        let sent: Sent = Arc::default();
        let seen = sent.clone();
        let answer = Arc::new(answer);
        let send: Send = Arc::new(move |method, url, body, _| {
            seen.lock()
                .unwrap()
                .push((method.as_str().to_owned(), url.clone(), body));
            let answer = answer(method.as_str(), &url).map(|(s, v)| (s, v.to_string()));
            Box::pin(async move { answer })
        });
        (
            HubFilings::new("https://hub.orbit/", send, registered),
            sent,
        )
    }

    const LIST: &str = "https://hub.orbit/api/v1/conn/environments/env%201/thread-filings";

    #[tokio::test(flavor = "current_thread")]
    async fn lists_once_and_keeps_readable_rows_of_this_environment() {
        let (hub, sent) = hub(
            |_, _| {
                Ok((
                    200,
                    json!({"data": [
                        {"environment_id": "env 1", "thread_id": "t1", "project": {"id": 7, "slug": "acme"}, "updated_at": "x"},
                        {"environment_id": "env 1", "thread_id": "t2", "project": {"id": "odd"}},
                        {"environment_id": "other", "thread_id": "third", "project": {"id": 8, "slug": "b"}},
                    ]}),
                ))
            },
            None,
        );
        let filings = hub.list("env 1".into()).await.unwrap();
        assert_eq!(
            filings,
            [ThreadFiling {
                thread_id: "t1".into(),
                project: OrbitProject {
                    id: 7,
                    slug: "acme".into()
                },
            }]
        );
        assert_eq!(*sent.lock().unwrap(), [("GET".into(), LIST.into(), None)]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn puts_and_deletes_one_thread_with_its_project_id() {
        let (hub, sent) = hub(
            |method, _| {
                Ok((
                    200,
                    if method == "PUT" {
                        json!({"data": {"environment_id": "env 1", "thread_id": "a/b", "project": {"id": 7, "slug": "renamed"}, "updated_at": "x"}})
                    } else {
                        json!({"data": {"removed": true}})
                    },
                ))
            },
            None,
        );
        let filed = hub.put("env 1".into(), "a/b".into(), 7).await.unwrap();
        assert_eq!(filed.project.slug, "renamed");
        assert!(hub.delete("env 1".into(), "a/b".into()).await.unwrap());
        let thread = format!("{LIST}/a%2Fb");
        assert_eq!(
            *sent.lock().unwrap(),
            [
                (
                    "PUT".into(),
                    thread.clone(),
                    Some(r#"{"project_id":7}"#.into())
                ),
                ("DELETE".into(), thread, None),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refusals_and_outages_are_typed_without_the_body() {
        for (status, expected) in [
            (401, FilingError::Denied),
            (403, FilingError::Denied),
            (404, FilingError::UnknownEnvironment),
            (422, FilingError::Rejected),
            (500, FilingError::Unavailable),
            (503, FilingError::Unavailable),
        ] {
            let (hub, _) = hub(
                move |_, _| Ok((status, json!({"error": {"code": "x", "message": "secret"}}))),
                None,
            );
            assert_eq!(hub.put("e".into(), "t".into(), 1).await, Err(expected));
            assert_eq!(hub.list("e".into()).await, Err(expected));
        }
        let (down, _) = hub(|_, _| Err("no route".into()), None);
        assert_eq!(down.list("e".into()).await, Err(FilingError::Unavailable));
        let (odd, _) = hub(|_, _| Ok((200, json!({"data": {"rows": []}}))), None);
        assert_eq!(odd.list("e".into()).await, Err(FilingError::Invalid));
        assert_eq!(
            odd.delete("e".into(), "t".into()).await,
            Err(FilingError::Invalid)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_task_owner_change_patches_the_task_and_reads_its_answer() {
        let (hub, sent) = hub(
            |_, _| {
                let owner = json!({"environment_id": "env 1", "thread_id": "t1"});
                Ok((
                    200,
                    json!({"data": {
                        "id": 41, "number": 3, "title": "Menu", "status": "reviewing", "owner": owner,
                        "project": {"id": 7, "slug": "acme", "name": "Acme", "code": "ACME"},
                        "manual_gate": "review_finished", "needs_attention": true,
                        "attention": {"reason": "check_failed", "message": null, "since": "x"},
                        "pull_request": {"number": 9, "url": "https://github.com/acme/app/pull/9"},
                        "updated_at": "2026-01-01T00:00:00Z",
                    }}),
                ))
            },
            None,
        );
        let owner = TaskOwner {
            environment_id: "env 1".into(),
            thread_id: "t1".into(),
        };
        let bound = hub.set_task_owner(41, owner.clone()).await.unwrap();
        assert_eq!(bound.owner, Some(owner));
        assert_eq!(
            json!(bound.task),
            json!({"taskId": 41, "taskKey": "ACME-3", "projectSlug": "acme", "title": "Menu",
                   "stage": "reviewing", "gate": "review_finished", "needsAttention": true,
                   "attentionReason": "check_failed", "pullRequestNumber": 9,
                   "pullRequestUrl": "https://github.com/acme/app/pull/9",
                   "updatedAt": "2026-01-01T00:00:00Z"})
        );
        let url = "https://hub.orbit/api/v1/tasks/41";
        let bind = r#"{"owner":{"environment_id":"env 1","thread_id":"t1"}}"#;
        assert_eq!(
            *sent.lock().unwrap(),
            [("PATCH".into(), url.into(), Some(bind.into()))]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn task_owner_refusals_are_typed() {
        for (status, code, expected) in [
            (403, "node_access.required", TaskOwnerError::Denied),
            (404, "not_found", TaskOwnerError::UnknownTask),
            (409, "tasks.owner_locked", TaskOwnerError::Ended),
            (409, "tasks.owner_busy", TaskOwnerError::OwnerBusy),
            (409, "extension.busy", TaskOwnerError::Rejected),
            (422, "validation_failed", TaskOwnerError::Rejected),
            (503, "x", TaskOwnerError::Unavailable),
            (200, "x", TaskOwnerError::Invalid),
        ] {
            let (hub, _) = hub(
                move |_, _| Ok((status, json!({"error": {"code": code}}))),
                None,
            );
            let owner = TaskOwner {
                environment_id: "env 1".into(),
                thread_id: "t1".into(),
            };
            assert_eq!(hub.set_task_owner(1, owner).await, Err(expected));
        }
    }

    /// Outside Orbit nothing is sent: a server that Orbit has not registered fails at once.
    #[tokio::test(flavor = "current_thread")]
    async fn sends_nothing_until_orbit_registers_this_server() {
        let registered = Arc::new(AtomicBool::new(false));
        let flag = registered.clone();
        let check: Registered = Arc::new(move || Ok(flag.load(Ordering::Relaxed)));
        let (hub, sent) = hub(|_, _| Ok((200, json!({"data": []}))), Some(check));
        assert_eq!(hub.list("e".into()).await, Err(FilingError::Unavailable));
        assert!(sent.lock().unwrap().is_empty());
        registered.store(true, Ordering::Relaxed);
        assert_eq!(hub.list("e".into()).await, Ok(vec![]));
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    /// The production path goes through `send_json` and the Laravel HTTP client.
    #[tokio::test(flavor = "current_thread")]
    async fn configured_filings_send_json_through_the_http_client() {
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .create();
        app.scope(async || {
            let http = laravel::http::client::fake()
                .with(
                    "hub.test/api/v1/conn/environments/env-1/thread-filings/t1",
                    json!({"data": {"environment_id": "env-1", "thread_id": "t1", "project": {"id": 3, "slug": "p"}, "updated_at": "x"}}),
                )
                .prevent_stray_requests();
            let unused: Registered = Arc::new(|| Ok(false));
            let hub = HubFilings::at(Some("https://hub.test".to_owned()), unused);
            let filed = hub.put("env-1".into(), "t1".into(), 3).await.unwrap();
            assert_eq!(filed.project.id, 3);
            http.assert_sent(|request| {
                request.method().as_str() == "PUT"
                    && request.url()
                        == "https://hub.test/api/v1/conn/environments/env-1/thread-filings/t1"
                    && request.has_header("accept", "application/json")
                    && request.has_header("content-type", "application/json")
            });
        })
        .await;
    }
}
