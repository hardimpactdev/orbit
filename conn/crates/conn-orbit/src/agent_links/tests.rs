//! Every branch of the Hub-first resolver, against a recording Gateway. Each test checks that
//! only passive Hub `GET`s went out: no wake, no Station session, no other method.

use std::sync::Mutex;

use serde_json::{Value, json};

use super::*;
use crate::gateway::{
    BoxFuture, GatewayError, GatewayMethod, GatewayResponse, checked_url_with_base,
};

const ENV: &str = "a5bf17aa-d514-4c78-a644-edf55dba343f";
const THREAD: &str = "orbit:2c2312ee-9b57-4e54-90f5-71e2e95dda17";
const TASK: i64 = 616;
const AGENT: i64 = 2570;

type Route = Box<dyn Fn(&GatewayRequest) -> Result<(u16, Value), GatewayError> + Send + Sync>;

struct Recording {
    route: Route,
    seen: Mutex<Vec<GatewayRequest>>,
}

impl Recording {
    fn new(
        route: impl Fn(&GatewayRequest) -> Result<(u16, Value), GatewayError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            route: Box::new(route),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn seen(&self) -> Vec<GatewayRequest> {
        self.seen.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn paths(&self) -> Vec<String> {
        self.seen().into_iter().map(|r| r.path).collect()
    }

    /// Every request was an allowlisted Hub `GET`: no wake, no Station session, no write.
    fn assert_passive(&self) {
        let base = url::Url::parse("https://gateway.orbit").expect("base");
        for request in self.seen() {
            assert_eq!(request.method, GatewayMethod::Get, "{request:?}");
            assert!(request.root, "{request:?}");
            assert!(!request.path.contains("wake"), "{request:?}");
            assert!(!request.path.contains("session"), "{request:?}");
            assert!(!request.path.starts_with("/environments"), "{request:?}");
            checked_url_with_base(&base, &request)
                .unwrap_or_else(|error| panic!("{request:?} is not allowed: {error}"));
        }
    }
}

impl GatewayTransport for Recording {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        let answer = (self.route)(&request);
        if let Ok(mut seen) = self.seen.lock() {
            seen.push(request);
        }
        Box::pin(async move {
            answer.map(|(status, body)| GatewayResponse {
                status,
                body: body.to_string(),
            })
        })
    }
}

fn awake() -> Value {
    json!({ "power": "awake", "setup": "ready", "station": "usable", "available_actions": [] })
}

fn asleep() -> Value {
    json!({ "power": "asleep", "setup": "ready", "station": "unavailable" })
}

fn task(status: &str, hub: Value, instance_id: Value, archived_at: Value) -> Value {
    json!({ "data": {
        "id": TASK,
        "parent_id": null,
        "title": "4D-2",
        "status": status,
        "instance_id": instance_id,
        "project": { "id": 78, "slug": "orbit", "name": "Orbit" },
        "brief": "b",
        "subtasks": [],
        "hub": hub,
        "archived_at": archived_at,
        "created_at": "2026-12-19T10:00:00Z",
        "updated_at": "2026-12-19T10:00:00Z",
    }})
}

fn conn(env: &str, thread: &str) -> Value {
    json!({ "environment_id": env, "thread_id": thread, "link": format!("conn://thread/{env}/{thread}") })
}

fn agents(env: &str) -> Value {
    json!({ "data": [
        {
            "id": AGENT, "role": "implementer", "scope": "subtask", "subtask_id": 617,
            "provider": "claude", "model": "claude-opus-5-5", "state": "working",
            "conn": conn(env, THREAD),
            "conversations": [{ "conn": conn(env, "orbit:first-round") }, { "conn": conn(env, THREAD) }],
            "created_at": "2026-12-19T10:00:00Z"
        },
        {
            "id": 2571, "role": "reviewer", "scope": "task", "subtask_id": null,
            "conn": conn(env, "orbit:review"), "conversations": [{ "conn": conn(env, "orbit:review") }]
        }
    ]})
}

fn attempt(id: i64, agent: i64, thread: &str, status: &str) -> Value {
    json!({
        "id": id, "agent_id": agent, "role": "implementer", "subtask_id": 617,
        "conn": conn(ENV, thread),
        "history": { "status": status, "reason": (status == "incomplete").then_some("truncated") },
        "children": []
    })
}

fn history_page(archived_at: Value, attempts: Value) -> Value {
    json!({
        "data": { "task_id": TASK, "archived_at": archived_at, "attempts": attempts },
        "meta": { "next_cursor": null }
    })
}

fn default_history() -> Value {
    history_page(
        Value::Null,
        json!([
            attempt(1, AGENT, "orbit:first-round", "incomplete"),
            attempt(2, 2571, "orbit:review", "complete"),
            attempt(3, AGENT, THREAD, "complete"),
        ]),
    )
}

/// A Hub answering `task` for the task, `agents` for its agents and `history` for its history.
fn hub(task: Value, agents: Value, history: Value) -> Arc<Recording> {
    let task_path = format!("/tasks/{TASK}");
    let agents_path = format!("/tasks/{TASK}/agents");
    let history_path = format!("/tasks/{TASK}/history");
    Recording::new(move |request| {
        let path = request.path.as_str();
        Ok(if path == task_path {
            (200, task.clone())
        } else if path == agents_path {
            (200, agents.clone())
        } else if path == history_path {
            (200, history.clone())
        } else {
            (
                404,
                json!({ "error": { "code": "http.404", "message": "no route" } }),
            )
        })
    })
}

fn target() -> AgentLinkTarget {
    AgentLinkTarget::task(TASK, ENV, THREAD)
}

async fn resolve(transport: &Arc<Recording>, target: &AgentLinkTarget) -> AgentLinkResult {
    AgentLinkResolver::new(Arc::clone(transport) as Arc<dyn GatewayTransport>)
        .resolve(target)
        .await
}

fn expect_history(result: AgentLinkResult) -> AgentLinkHistory {
    match result {
        Ok(AgentLinkDisposition::History(history)) => history,
        other => panic!("expected history, got {other:?}"),
    }
}

#[tokio::test]
async fn agent_links_live_requires_fresh_awake_ready_station() {
    let transport = hub(
        task("running", awake(), json!(77), Value::Null),
        agents(ENV),
        default_history(),
    );
    let live = resolve(&transport, &target()).await;
    assert_eq!(
        live,
        Ok(AgentLinkDisposition::Live(LiveAgentLink {
            task_id: TASK,
            agent_id: AGENT,
            conversation: ConversationRef {
                environment_id: ENV.to_owned(),
                thread_id: THREAD.to_owned(),
            },
        }))
    );
    // A second resolution reads Hub again: nothing is cached.
    let again = resolve(&transport, &target().with_agent(AGENT)).await;
    assert!(
        matches!(again, Ok(AgentLinkDisposition::Live(_))),
        "{again:?}"
    );
    assert_eq!(
        transport.paths(),
        [
            "/tasks/616",
            "/tasks/616/agents",
            "/tasks/616",
            "/tasks/616/agents"
        ]
    );
    transport.assert_passive();

    // Every one of awake, ready and usable is required, as is Hub's block itself.
    for (hub_state, reason) in [
        (
            json!({ "power": "awake", "setup": "ready", "station": "unknown" }),
            HistoryReason::NotReady,
        ),
        (
            json!({ "power": "awake", "setup": "not_ready", "station": "unavailable" }),
            HistoryReason::NotReady,
        ),
        (
            json!({ "power": "unknown", "setup": "ready", "station": "usable" }),
            HistoryReason::NotReady,
        ),
        (Value::Null, HistoryReason::NotReady),
    ] {
        let transport = hub(
            task("running", hub_state.clone(), json!(77), Value::Null),
            agents(ENV),
            default_history(),
        );
        let history = expect_history(resolve(&transport, &target()).await);
        assert_eq!(history.reason, reason, "{hub_state}");
        assert_eq!(history.agent_id, Some(AGENT));
        assert_eq!(history.attempt_id, Some(3));
        assert_eq!(history.state, AgentHistoryState::Available);
        transport.assert_passive();
    }
}

#[tokio::test]
async fn agent_links_sleeping_returns_history_without_wake() {
    let transport = hub(
        task("running", asleep(), json!(77), Value::Null),
        agents(ENV),
        default_history(),
    );
    let history = expect_history(resolve(&transport, &target()).await);
    assert_eq!(history.reason, HistoryReason::Asleep);
    assert_eq!(history.task_id, TASK);
    assert_eq!(history.agent_id, Some(AGENT));
    assert_eq!(history.attempt_id, Some(3));
    assert_eq!(history.state, AgentHistoryState::Available);
    assert_eq!(
        history
            .attempts
            .iter()
            .map(|a| (a.attempt_id, a.state))
            .collect::<Vec<_>>(),
        [
            (1, AgentHistoryState::Incomplete),
            (3, AgentHistoryState::Available)
        ]
    );
    assert_eq!(history.attempts[0].reason.as_deref(), Some("truncated"));
    assert_eq!(
        transport.paths(),
        ["/tasks/616", "/tasks/616/agents", "/tasks/616/history"]
    );
    let history_request = &transport.seen()[2];
    assert_eq!(
        history_request.query.get("limit").map(String::as_str),
        Some("20")
    );
    transport.assert_passive();

    // A link naming its attempt reads only that attempt.
    let transport = hub(
        task("running", asleep(), json!(77), Value::Null),
        agents(ENV),
        history_page(
            Value::Null,
            json!([attempt(1, AGENT, "orbit:first-round", "incomplete")]),
        ),
    );
    let history = expect_history(
        resolve(
            &transport,
            &AgentLinkTarget::task(TASK, ENV, "orbit:first-round").with_attempt(1),
        )
        .await,
    );
    assert_eq!(history.attempt_id, Some(1));
    assert_eq!(history.state, AgentHistoryState::Incomplete);
    assert_eq!(
        transport.seen()[2].query.get("attempt").map(String::as_str),
        Some("1")
    );
    transport.assert_passive();
}

#[tokio::test]
async fn agent_links_deleted_returns_history_states() {
    // A completed task whose Instance was removed: Hub reports no Instance and no live state.
    let gone = || task("completed", json!({}), Value::Null, Value::Null);
    let transport = hub(gone(), agents(ENV), default_history());
    let history = expect_history(resolve(&transport, &target()).await);
    assert_eq!(history.reason, HistoryReason::Gone);
    assert_eq!(history.state, AgentHistoryState::Available);
    transport.assert_passive();

    // The removed Instance's earlier round: Hub stored an incomplete export.
    let transport = hub(gone(), agents(ENV), default_history());
    let history = expect_history(
        resolve(
            &transport,
            &AgentLinkTarget::task(TASK, ENV, "orbit:first-round"),
        )
        .await,
    );
    assert_eq!(history.reason, HistoryReason::Gone);
    assert_eq!(history.attempt_id, Some(1));
    assert_eq!(history.state, AgentHistoryState::Incomplete);

    // No export stored.
    let transport = hub(
        gone(),
        agents(ENV),
        history_page(
            Value::Null,
            json!([attempt(3, AGENT, THREAD, "unavailable")]),
        ),
    );
    let history = expect_history(resolve(&transport, &target()).await);
    assert_eq!(history.state, AgentHistoryState::Unavailable);
    assert_eq!(history.attempt_id, Some(3));

    // Hub lists no attempt for the link at all.
    let transport = hub(
        gone(),
        json!({ "data": [] }),
        history_page(Value::Null, json!([])),
    );
    let history = expect_history(resolve(&transport, &target()).await);
    assert_eq!(history.state, AgentHistoryState::Unavailable);
    assert_eq!(history.agent_id, None);
    assert_eq!(history.attempt_id, None);
    assert!(history.attempts.is_empty());

    // An archived task: every attempt reads archived, whatever Hub stored.
    let at = json!("2026-12-18T09:00:00Z");
    let transport = hub(
        task("completed", json!({}), Value::Null, at.clone()),
        agents(ENV),
        history_page(at.clone(), json!([attempt(3, AGENT, THREAD, "archived")])),
    );
    let history = expect_history(resolve(&transport, &target()).await);
    assert_eq!(history.state, AgentHistoryState::Archived);
    assert!(
        history
            .attempts
            .iter()
            .all(|a| a.state == AgentHistoryState::Archived)
    );
    transport.assert_passive();

    // A task still running on an Instance Hub reports removing: gone, never live.
    let transport = Recording::new(|request| {
        Ok(match request.path.as_str() {
            "/tasks/616" => {
                let mut body = task("running", awake(), json!(77), Value::Null);
                body["data"]["workspace"] = json!({
                    "instance_id": 77, "name": "task-616", "status": "removing",
                    "conn_environment_id": ENV
                });
                (200, body)
            }
            "/tasks/616/agents" => (200, agents(ENV)),
            _ => (200, default_history()),
        })
    });
    let history = expect_history(resolve(&transport, &target()).await);
    assert_eq!(history.reason, HistoryReason::Gone);
    transport.assert_passive();
}

#[tokio::test]
async fn agent_links_revoked_fails_closed() {
    let refusal = |status: u16, code: &str| {
        (
            status,
            json!({ "error": { "code": code, "message": format!("refused: {code}") } }),
        )
    };
    for ((status, body), reason) in [
        (
            refusal(403, "node_access.required"),
            RevokedReason::AccessRequired,
        ),
        (
            refusal(403, "peer.identity_unknown"),
            RevokedReason::NotANode,
        ),
        (refusal(403, "something.else"), RevokedReason::Denied),
        (
            refusal(401, "auth.required"),
            RevokedReason::Unauthenticated,
        ),
        (refusal(404, "not_found"), RevokedReason::TaskNotFound),
    ] {
        let transport = Recording::new(move |_| Ok((status, body.clone())));
        let result = resolve(&transport, &target()).await;
        match result {
            Ok(AgentLinkDisposition::Revoked(revoked)) => {
                assert_eq!(revoked.reason, reason);
                assert_eq!(revoked.task_id, Some(TASK));
            }
            other => panic!("expected revoked, got {other:?}"),
        }
        // The refusal ends resolution: nothing after the task read.
        assert_eq!(transport.paths(), ["/tasks/616"]);
        transport.assert_passive();
    }

    // A refusal of the agents or history read revokes too.
    for refused in ["/tasks/616/agents", "/tasks/616/history"] {
        let transport = Recording::new(move |request| {
            Ok(if request.path == refused {
                refusal(403, "node_access.required")
            } else if request.path == "/tasks/616" {
                (200, task("running", asleep(), json!(77), Value::Null))
            } else {
                (200, agents(ENV))
            })
        });
        let result = resolve(&transport, &target()).await;
        assert!(
            matches!(
                &result,
                Ok(AgentLinkDisposition::Revoked(AgentLinkRevoked {
                    reason: RevokedReason::AccessRequired,
                    ..
                }))
            ),
            "{refused}: {result:?}"
        );
        transport.assert_passive();
    }
}

#[tokio::test]
async fn agent_links_transport_error_does_not_imply_revoked() {
    // The transport's message names a URL with a secret: it must not reach the error.
    let down = Recording::new(|_| {
        Err(GatewayError::Network(
            "https://gateway.orbit/api/v1/tasks/616?token=hub-secret".to_owned(),
        ))
    });
    let error = resolve(&down, &target()).await.expect_err("fails closed");
    assert_eq!(error.reason, AgentLinkErrorReason::Unreachable);
    assert!(!error.message.contains("hub-secret"), "{}", error.message);
    assert_eq!(down.paths(), ["/tasks/616"]);
    down.assert_passive();

    let timeout = Recording::new(|_| Err(GatewayError::Timeout));
    let error = resolve(&timeout, &target())
        .await
        .expect_err("fails closed");
    assert_eq!(error.reason, AgentLinkErrorReason::Unreachable);

    for (status, body, reason) in [
        (
            500,
            json!({ "error": { "code": "server.error", "message": "boom" } }),
            AgentLinkErrorReason::Gateway,
        ),
        (
            409,
            json!({ "error": { "code": "extension.disabled", "message": "off" } }),
            AgentLinkErrorReason::Gateway,
        ),
        (502, json!("bad gateway"), AgentLinkErrorReason::Gateway),
        (
            200,
            json!({ "unexpected": true }),
            AgentLinkErrorReason::InvalidResponse,
        ),
    ] {
        let transport = Recording::new(move |_| Ok((status, body.clone())));
        let error = resolve(&transport, &target())
            .await
            .expect_err("fails closed");
        assert_eq!(error.reason, reason, "{status}");
        transport.assert_passive();
    }

    // A transport failure after Hub ruled out live still fails closed, never revoked or live.
    let transport = Recording::new(|request| match request.path.as_str() {
        "/tasks/616" => Ok((200, task("running", asleep(), json!(77), Value::Null))),
        "/tasks/616/agents" => Ok((200, agents(ENV))),
        _ => Err(GatewayError::Network("reset".to_owned())),
    });
    let error = resolve(&transport, &target())
        .await
        .expect_err("fails closed");
    assert_eq!(error.reason, AgentLinkErrorReason::Unreachable);
    transport.assert_passive();

    // The agents read failing leaves no way to confirm identity: an error, not live.
    let transport = Recording::new(|request| match request.path.as_str() {
        "/tasks/616" => Ok((200, task("running", awake(), json!(77), Value::Null))),
        _ => Err(GatewayError::Timeout),
    });
    let error = resolve(&transport, &target())
        .await
        .expect_err("fails closed");
    assert_eq!(error.reason, AgentLinkErrorReason::Unreachable);
    transport.assert_passive();
}

#[tokio::test]
async fn agent_links_stale_environment_mismatch_does_not_open_live() {
    let stale_env = "0d0d0d0d-0000-4000-8000-000000000000";
    // A saved link to the agent's thread on an environment Hub no longer records.
    let transport = hub(
        task("running", awake(), json!(77), Value::Null),
        agents(ENV),
        default_history(),
    );
    let history =
        expect_history(resolve(&transport, &AgentLinkTarget::task(TASK, stale_env, THREAD)).await);
    assert_eq!(history.reason, HistoryReason::Mismatch);
    assert_eq!(history.conversation.environment_id, stale_env);
    transport.assert_passive();

    // A thread no agent of the task ran.
    let transport = hub(
        task("running", awake(), json!(77), Value::Null),
        agents(ENV),
        default_history(),
    );
    let history =
        expect_history(resolve(&transport, &AgentLinkTarget::task(TASK, ENV, "orbit:other")).await);
    assert_eq!(history.reason, HistoryReason::Mismatch);
    assert_eq!(history.agent_id, None);
    assert_eq!(history.state, AgentHistoryState::Unavailable);

    // The link names another agent than the one that ran the thread.
    let transport = hub(
        task("running", awake(), json!(77), Value::Null),
        agents(ENV),
        default_history(),
    );
    let history = expect_history(resolve(&transport, &target().with_agent(2571)).await);
    assert_eq!(history.reason, HistoryReason::Mismatch);

    // Hub's agents disagree on the environment.
    let mut split = agents(ENV);
    split["data"][1]["conn"] = conn(stale_env, "orbit:review");
    let transport = hub(
        task("running", awake(), json!(77), Value::Null),
        split,
        default_history(),
    );
    let history = expect_history(resolve(&transport, &target()).await);
    assert_eq!(history.reason, HistoryReason::Mismatch);

    // Inventory names another environment for the task's Instance.
    let transport = Recording::new(move |request| {
        Ok(match request.path.as_str() {
            "/tasks/616" => {
                let mut body = task("running", awake(), json!(77), Value::Null);
                body["data"]["workspace"] = json!({
                    "instance_id": 77, "name": "task-616", "status": "active",
                    "conn_environment_id": stale_env
                });
                (200, body)
            }
            "/tasks/616/agents" => (200, agents(ENV)),
            _ => (200, default_history()),
        })
    });
    let history = expect_history(resolve(&transport, &target()).await);
    assert_eq!(history.reason, HistoryReason::Mismatch);
    transport.assert_passive();
}

/// A fleet with Node `env-node`, Instance 77 (`ENV`) and Instance 78 (`env-78`, no task).
fn fleet_and_tasks(task_hub: Value) -> Arc<Recording> {
    Recording::new(move |request| {
        let data = match request.path.as_str() {
            "/nodes" => json!([{
                "name": "nick", "host": "10.44.0.6", "online": true, "roles": [],
                "conn": { "environment_id": "env-node", "label": "nick", "url": "http://10.44.0.6:3773" }
            }]),
            "/instances" => json!([
                {
                    "id": 77, "project_id": 78, "project": "orbit", "node": "beast",
                    "name": "task-616", "status": "active", "power": "asleep",
                    "conn": { "environment_id": ENV, "url": "http://10.44.0.7:3800" }
                },
                {
                    "id": 78, "project_id": 78, "project": "orbit", "node": "beast",
                    "name": "default", "status": "active", "power": "awake",
                    "conn": { "environment_id": "env-78", "url": "http://10.44.0.7:3801" }
                }
            ]),
            "/projects" => json!([{ "id": 78, "name": "Orbit", "slug": "orbit" }]),
            "/tasks" => json!([
                {
                    "id": 600, "title": "older", "status": "completed", "instance_id": 70,
                    "project": { "id": 78, "slug": "orbit", "name": "Orbit" }
                },
                {
                    "id": TASK, "title": "4D-2", "status": "running", "instance_id": 77,
                    "project": { "id": 78, "slug": "orbit", "name": "Orbit" }
                }
            ]),
            "/tasks/616" => {
                return Ok((
                    200,
                    task("running", task_hub.clone(), json!(77), Value::Null),
                ));
            }
            "/tasks/616/agents" => return Ok((200, agents(ENV))),
            "/tasks/616/history" => return Ok((200, default_history())),
            other => panic!("unexpected path {other}"),
        };
        Ok((
            200,
            json!({ "data": data, "meta": { "next_cursor": null } }),
        ))
    })
}

#[tokio::test]
async fn agent_links_bare_thread_takes_its_task_only_from_hub_records() {
    // The thread's environment is Instance 77, which Hub's task list ties to task 616.
    let transport = fleet_and_tasks(asleep());
    let history = expect_history(resolve(&transport, &AgentLinkTarget::thread(ENV, THREAD)).await);
    assert_eq!(history.task_id, TASK);
    assert_eq!(history.reason, HistoryReason::Asleep);
    transport.assert_passive();

    let transport = fleet_and_tasks(awake());
    let live = resolve(&transport, &AgentLinkTarget::thread(ENV, THREAD)).await;
    assert!(
        matches!(
            live,
            Ok(AgentLinkDisposition::Live(LiveAgentLink {
                task_id: TASK,
                ..
            }))
        ),
        "{live:?}"
    );
    transport.assert_passive();

    for (environment, expected) in [
        ("env-unknown", NotTaskAgent::EnvironmentNotListed),
        ("env-node", NotTaskAgent::NotAnInstance),
        ("env-78", NotTaskAgent::NoTask),
    ] {
        let transport = fleet_and_tasks(awake());
        let result = resolve(&transport, &AgentLinkTarget::thread(environment, THREAD)).await;
        assert_eq!(
            result,
            Ok(AgentLinkDisposition::NotTaskAgent(expected)),
            "{environment}"
        );
        // A thread ID alone never selects a task.
        assert!(
            !transport.paths().iter().any(|p| p.starts_with("/tasks/")),
            "{environment}"
        );
        transport.assert_passive();
    }

    // A fleet refusal revokes; a fleet outage fails closed.
    let refused = Recording::new(|_| {
        Ok((
            403,
            json!({ "error": { "code": "node_access.required", "message": "no" } }),
        ))
    });
    let result = resolve(&refused, &AgentLinkTarget::thread(ENV, THREAD)).await;
    assert!(
        matches!(result, Ok(AgentLinkDisposition::Revoked(_))),
        "{result:?}"
    );
    let down = Recording::new(|_| Err(GatewayError::Network("down".to_owned())));
    let error = resolve(&down, &AgentLinkTarget::thread(ENV, THREAD))
        .await
        .expect_err("fails closed");
    assert_eq!(error.reason, AgentLinkErrorReason::Unreachable);
    down.assert_passive();
}

#[tokio::test]
async fn agent_links_missing_route_after_task_read_is_not_revoked() {
    // A Gateway without `task:agent:list` or `task:history` answers `404 not_found`, the code Hub
    // uses for a missing task. After `task:show` found the task, that 404 fails closed.
    let not_found = || {
        (
            404,
            json!({ "error": { "code": "not_found", "message": "Not Found" } }),
        )
    };
    for (missing, task_hub) in [
        ("/tasks/616/agents", awake()),
        ("/tasks/616/agents", asleep()),
        ("/tasks/616/history", asleep()),
    ] {
        let transport = Recording::new(move |request| {
            Ok(match request.path.as_str() {
                path if path == missing => not_found(),
                "/tasks/616" => (
                    200,
                    task("running", task_hub.clone(), json!(77), Value::Null),
                ),
                "/tasks/616/agents" => (200, agents(ENV)),
                _ => (200, default_history()),
            })
        });
        let result = resolve(&transport, &target()).await;
        let error = match result {
            Err(error) => error,
            other => panic!("{missing}: expected a fail-closed error, got {other:?}"),
        };
        assert_eq!(error.reason, AgentLinkErrorReason::Gateway, "{missing}");
        transport.assert_passive();
    }

    // A link naming its attempt on such a Gateway opens empty history, never revoked.
    let transport = Recording::new(move |request| {
        Ok(match request.path.as_str() {
            "/tasks/616/history" => not_found(),
            "/tasks/616" => (200, task("running", asleep(), json!(77), Value::Null)),
            _ => (200, agents(ENV)),
        })
    });
    let history = expect_history(resolve(&transport, &target().with_attempt(3)).await);
    assert_eq!(history.state, AgentHistoryState::Unavailable);
    assert_eq!(history.reason, HistoryReason::Asleep);
    transport.assert_passive();

    // The task read's own 404 still means Hub has no such task.
    let transport = Recording::new(move |_| Ok(not_found()));
    let result = resolve(&transport, &target()).await;
    assert!(
        matches!(
            &result,
            Ok(AgentLinkDisposition::Revoked(AgentLinkRevoked {
                reason: RevokedReason::TaskNotFound,
                ..
            }))
        ),
        "{result:?}"
    );
}
