//! The Orbit Hub's thread filings over HTTP, for `/mcp` (`conn_mcp::ThreadFilings`):
//!
//! - `GET /api/v1/conn/environments/{environment}/thread-filings` lists the environment's
//!   filings, once per `conn_thread_list` or `conn_thread_read`;
//! - `PUT .../thread-filings/{thread}` with `{"project_id": n}` files or moves a thread;
//! - `DELETE .../thread-filings/{thread}` unfiles it.
//!
//! Requests go through [`crate::orbit_link::send_json`]: `laravel::http::client::Client`,
//! trusting the OS/Orbit CA store natively, with a bounded response body. Orbit knows this
//! machine by its WireGuard address, so a request carries no credential. The Gateway address
//! is chosen as for the other Hub calls (`ORBIT_GATEWAY_URL`, the saved address, else
//! `https://gateway.orbit`).
//!
//! The Hub is asked only once Orbit serves this server: a configured Gateway address, or a
//! live "Orbit Gateway" registration session. Otherwise every call fails as unavailable at
//! once, so a server outside Orbit never waits on an address it cannot reach. A filing is a
//! label only; nothing here changes a thread.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use conn_engine::BoxFuture;
use conn_mcp::{FilingError, OrbitProject, ThreadFiling, ThreadFilings};
use conn_support::ids::encode_component as encode;
use serde_json::{Value, json};

use crate::services::http_client::Method;

/// Whether Orbit has registered this server (a live "Orbit Gateway" session). Read again
/// until it is true, since registration can finish after the server starts.
pub type Registered =
    Arc<dyn Fn() -> Result<bool, crate::auth::AuthError> + std::marker::Send + Sync>;

/// The registered check for a server whose sessions live in `auth`.
pub fn registered_by(auth: Arc<crate::auth::AuthStore>) -> Registered {
    Arc::new(move || auth.has_session_labeled(crate::auth::ORBIT_GATEWAY_REGISTRATION_LABEL))
}

/// How long a list may take: it runs inside every thread list and read.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a filing write may take.
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// One HTTP request: `(method, url, JSON body, timeout)` to `(status, body)`, or `Err` when
/// the Gateway could not be reached. [`crate::orbit_link::send_json`] in a server.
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
    /// Orbit serves this server: set from the start when the Gateway address is configured,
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
    /// Filings at `gateway_url` through `send`. `registered` says whether Orbit has registered
    /// this server; `None` means Orbit serves it from the start.
    pub fn new(gateway_url: &str, send: Send, registered: Option<Registered>) -> Self {
        Self {
            base: gateway_url.trim_end_matches('/').to_owned(),
            send,
            serving: AtomicBool::new(registered.is_none()),
            registered,
        }
    }

    /// The filings of the server in `state_dir`, over HTTP. Blocking: it reads a state file.
    pub fn for_server(state_dir: &Path, registered: Registered) -> Self {
        let configured = crate::orbit_link::configured_gateway(state_dir);
        let url = configured
            .clone()
            .unwrap_or_else(|| crate::orbit_link::DEFAULT_GATEWAY_URL.to_owned());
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
            HubFilings::new("https://gateway.orbit/", send, registered),
            sent,
        )
    }

    const LIST: &str = "https://gateway.orbit/api/v1/conn/environments/env%201/thread-filings";

    #[tokio::test(flavor = "current_thread")]
    async fn lists_once_and_keeps_readable_rows_of_this_environment() {
        let (hub, sent) = hub(
            |_, _| {
                Ok((
                    200,
                    json!({"data": [
                        {"environment_id": "env 1", "thread_id": "t1", "project": {"id": 7, "slug": "acme"}, "updated_at": "x"},
                        {"environment_id": "env 1", "thread_id": "t2", "project": {"id": "odd"}},
                        {"environment_id": "other", "thread_id": "t3", "project": {"id": 8, "slug": "b"}},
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
    async fn for_server_sends_json_through_the_http_client() {
        let dir = std::env::temp_dir().join(format!("conn-filings-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::orbit_link::GATEWAY_FILE),
            "https://gateway.test\n",
        )
        .unwrap();
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .create();
        app.scope(async || {
            let http = laravel::http::client::fake()
                .with(
                    "gateway.test/api/v1/conn/environments/env-1/thread-filings/t1",
                    json!({"data": {"environment_id": "env-1", "thread_id": "t1", "project": {"id": 3, "slug": "p"}, "updated_at": "x"}}),
                )
                .prevent_stray_requests();
            let unused: Registered = Arc::new(|| Ok(false));
            let hub = HubFilings::for_server(&dir, unused);
            let filed = hub.put("env-1".into(), "t1".into(), 3).await.unwrap();
            assert_eq!(filed.project.id, 3);
            http.assert_sent(|request| {
                request.method().as_str() == "PUT"
                    && request.url()
                        == "https://gateway.test/api/v1/conn/environments/env-1/thread-filings/t1"
                    && request.has_header("accept", "application/json")
                    && request.has_header("content-type", "application/json")
            });
        })
        .await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
