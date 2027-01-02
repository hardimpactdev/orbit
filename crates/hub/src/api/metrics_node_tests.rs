//! A node that runs Metrics and computes the Tasks report, with the agent's own code behind the test Hub's bus.

use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use chrono::{DateTime, Utc};
use laravel::Application;
use orbit_agent::{
    advisories::{self, fixture::Feeds},
    task_insights::Store,
};
use orbit_extension::task_insights::{Cursor, FactsCall, Query, Reply, Report, RollingQuery};
use orbit_proto::{ActionError, rpc::kind};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    api::tests::{TestState, call, state},
    bus::{Bus, fake::Agent},
    db,
};

pub(crate) const NODE: &str = "metrics-1";

/// The MCP test Hub with an agent on its bus.
pub(crate) fn app() -> Application {
    crate::app::testing_mcp_with(|state| {
        let bus = Bus::new(state.nats.clone(), &state.subject_prefix);
        state.bus = Arc::new(bus.with_agent(Agent::new(|_, _| Ok(json!({})))));
    })
}

pub(crate) struct MetricsNode {
    agent: Arc<Agent>,
    folder: tempfile::TempDir,
    store: Arc<Mutex<Store>>,
    advisories: Arc<Mutex<Arc<advisories::Store>>>,
    trouble: Arc<Mutex<Trouble>>,
}

/// What keeps the node from answering.
#[derive(Default)]
struct Trouble {
    /// What it answers to every call instead.
    error: Option<String>,
    /// How many more pages it takes before it is away. No limit without one.
    pages: Option<usize>,
}

impl Trouble {
    fn with(&mut self, asked: &str, params: &Value) -> Option<String> {
        if let Some(pages) = self
            .pages
            .as_mut()
            .filter(|_| asked == kind::METRICS_TASK_FACTS && params.get("apply").is_some())
        {
            let Some(left) = pages.checked_sub(1) else {
                return Some("synthetic.away: the agent went away".into());
            };
            *pages = left;
        }
        self.error.clone()
    }
}

fn answer<C: DeserializeOwned, R: Serialize>(
    params: &Value,
    run: impl FnOnce(C) -> Result<R, String>,
) -> Result<Value, ActionError> {
    // As it travels.
    let call = serde_json::from_str(&params.to_string()).unwrap();
    run(call)
        .map(|reply| serde_json::to_value(reply).unwrap())
        .map_err(ActionError::from)
}

impl MetricsNode {
    /// Places Metrics on a node of `app`, whose copy of the task facts is complete.
    pub(crate) async fn start(app: &Application, s: &TestState) -> Self {
        let node = Self::place(app, s).await;
        tick().await.unwrap();
        node
    }

    /// Places Metrics on a node of `app` that has no copy of the task facts yet.
    pub(crate) async fn place(app: &Application, s: &TestState) -> Self {
        let agent = Arc::clone(state(app).await.bus.agent().unwrap());
        let folder = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Store::at(folder.path().join("facts"))));
        // It has no copy of a feed, and nobody is at the address to get one from.
        let feeds = advisories::Store::at(folder.path().join("none"), "http://127.0.0.1:9");
        let advisories = Arc::new(Mutex::new(Arc::new(feeds)));
        let trouble = Arc::<Mutex<Trouble>>::default();
        let (held, away) = (Arc::clone(&store), Arc::clone(&trouble));
        let public = Arc::clone(&advisories);
        agent.answers_for(NODE, move |asked, params| {
            if !asked.starts_with("metrics.task_") && !asked.starts_with("metrics.advisories") {
                return None;
            }
            if let Some(error) = away.lock().unwrap().with(asked, params) {
                return Some(Err(ActionError::from(error)));
            }
            let store = held.lock().unwrap();
            let public = public.lock().unwrap();
            Some(match asked {
                kind::METRICS_TASK_FACTS => answer(params, |call: FactsCall| store.sync(call)),
                kind::METRICS_TASK_REPORT => answer(params, |query: Query| store.answer(&query)),
                kind::METRICS_TASK_ROLLING => {
                    answer(params, |query: RollingQuery| store.rolling(&query))
                }
                kind::METRICS_ADVISORIES => {
                    answer(params, |query| public.answer(&query, Utc::now()))
                }
                kind::METRICS_ADVISORIES_ASSESS => {
                    answer(params, |call| public.assess(&call, Utc::now()))
                }
                kind::METRICS_ADVISORIES_REFRESH => {
                    answer(params, |_: orbit_proto::advisories::Refresh| {
                        Ok(public.feeds(Utc::now()))
                    })
                }
                _ => return None,
            })
        });
        let now = Utc::now();
        db::insert_node(NODE, "10.1.2.3", &["app-prod".into()], now)
            .await
            .unwrap();
        db::set_role(NODE, "app-prod", "active", now).await.unwrap();
        db::record_seal_key(NODE, &agent.seal_key(NODE))
            .await
            .unwrap();
        crate::presence::test_heartbeat(NODE, now).await.unwrap();
        let enable = "/api/v1/extensions/metrics/enable";
        let (status, body) = call(s, Method::POST, enable, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        db::sql(
            "INSERT INTO metrics_stack (id, node, domain, deployment, readiness)
             VALUES (1, (SELECT id FROM nodes WHERE name = ?1), 'metrics.orbit', 'd', 'ready')",
        )
        .unwrap()
        .bind(NODE)
        .statement()
        .await
        .unwrap();
        Self {
            agent,
            folder,
            store,
            advisories,
            trouble,
        }
    }

    /// The node gets its advisories from `feeds` from here on, and has the copies of now.
    pub(crate) async fn follow(&self, feeds: &Feeds) {
        *self.advisories.lock().unwrap() = Arc::new(feeds.store(self.folder.path()));
        self.refresh(Utc::now()).await;
    }

    /// The node checks its feeds as it would at `at`, if that is due then.
    pub(crate) async fn refresh(&self, at: DateTime<Utc>) {
        let advisories = Arc::clone(&self.advisories.lock().unwrap());
        advisories.refresh(at).await;
    }

    /// The agent process starts again.
    pub(crate) fn restart(&self) {
        *self.store.lock().unwrap() = Store::at(self.folder.path().join("facts"));
    }

    /// The agent answers every call with `error` from here on, or again as it should.
    pub(crate) fn fail(&self, error: Option<&str>) {
        self.trouble.lock().unwrap().error = error.map(str::to_owned);
    }

    /// The agent goes away after it took this many more pages, or never.
    pub(crate) fn take_pages(&self, pages: Option<usize>) {
        self.trouble.lock().unwrap().pages = pages;
    }

    /// Puts another copy in the place of this one: what an agent has that got `pages` and nothing else.
    pub(crate) fn have_only(&self, pages: &[FactsCall]) -> Cursor {
        std::fs::remove_file(self.folder.path().join("facts")).unwrap();
        self.restart();
        for page in pages {
            self.sync(page.clone());
        }
        self.sync(FactsCall::Ask)
    }

    pub(crate) fn sync(&self, call: FactsCall) -> Cursor {
        self.store.lock().unwrap().sync(call).unwrap()
    }

    /// The params of every call of `kind` that the node got, oldest first.
    pub(crate) fn asked(&self, kind: &str) -> Vec<Value> {
        let runs = self.agent.runs().into_iter();
        runs.filter(|run| run.kind == kind && run.node == NODE)
            .map(|run| run.params)
            .collect()
    }

    /// Every page of facts that the node got, oldest first, as they were sent.
    pub(crate) fn pages(&self) -> Vec<FactsCall> {
        let calls = self.asked(kind::METRICS_TASK_FACTS).into_iter();
        let calls = calls.map(|call| serde_json::from_value(call).unwrap());
        calls
            .filter(|call| matches!(call, FactsCall::Apply(_)))
            .collect()
    }

    /// The report of the last question again, had it been asked at `now`.
    pub(crate) fn report_at(&self, now: DateTime<Utc>) -> Report {
        let last = self.asked(kind::METRICS_TASK_REPORT).pop().unwrap();
        let query = Query {
            now,
            ..serde_json::from_value(last).unwrap()
        };
        match self.store.lock().unwrap().answer(&query).unwrap() {
            Reply::Report(report) => *report,
            Reply::Behind(cursor) => panic!("behind at {cursor:?}"),
        }
    }
}

/// One run of what keeps the node up to date in the background.
pub(crate) async fn tick() -> orbit_extension::HostResult<()> {
    let registry = crate::extensions::registry();
    let work = registry.find("tasks").unwrap().scheduled_work();
    (work.last().unwrap().tick)().await
}

/// The answer to `uri`, a read of the Tasks report, once the node has every change. Work that goes on in the background, such as
/// the end of a merged task, can change a task again right after a run of [`tick`]. The refusal then says to try again.
pub(crate) async fn read(s: &TestState, uri: &str) -> (StatusCode, Value) {
    let mut answer = (StatusCode::SERVICE_UNAVAILABLE, Value::Null);
    for _ in 0..50 {
        tick().await.unwrap();
        answer = call(s, Method::GET, uri, None).await;
        if answer.1["error"]["details"]["reason"] != "catching_up" {
            break;
        }
    }
    answer
}
