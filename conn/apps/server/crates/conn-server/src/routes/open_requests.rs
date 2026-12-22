//! Questions and approvals open at the same time, over the authenticated event stream.
//!
//! The fake provider's session gets typed provider events, one commit each: a question `Q`,
//! an approval `P`, their answers and removals. After each step the test waits until the
//! engine committed it, then runs a marker turn on another thread and reads the stream up to
//! that marker's `turn_finished`. Every event before the marker is the step's: the test
//! asserts each one's type, thread and request ID, and their exact count.
//!
//! The shell shows an approval before a question. That display choice must never resolve the
//! question, and an answer to the hidden request must still close it.

use conn_provider::ProviderEvent;
use tokio::sync::mpsc;

use super::*;

const Q: &str = "synthetic-question";
const P: &str = "synthetic-approval";
const S: &str = "synthetic-secret";
const MARKER: &str = "marker";

/// One open event stream and what it read so far.
struct Events {
    stream: tokio::net::TcpStream,
    seen: String,
    /// Events already handed to the test.
    taken: usize,
    /// Marker turns finished so far.
    markers: usize,
}

/// A step's events: (type, thread, request ID or run ID).
type Step = Vec<(String, String, String)>;

fn step(events: &[Value]) -> Step {
    events
        .iter()
        .map(|e| {
            let subject = e["requestId"]
                .as_str()
                .or(e["runId"].as_str())
                .unwrap_or_default();
            (
                e["type"].as_str().unwrap_or_default().to_owned(),
                e["threadId"].as_str().unwrap_or_default().to_owned(),
                subject.to_owned(),
            )
        })
        .collect()
}

fn ev(kind: &str, thread: &str, subject: &str) -> (String, String, String) {
    (kind.to_owned(), thread.to_owned(), subject.to_owned())
}

impl Events {
    /// Opens the stream and reads its initial state up to `synchronized`.
    async fn open(server: &Server) -> (Self, Vec<Value>) {
        let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
        let request = format!(
            "GET /api/orbit/events HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {}\r\n\r\n",
            server.token
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut seen = String::new();
        let events = read_events(&mut stream, &mut seen, |e| {
            e.iter().any(|e| e["type"] == "synchronized")
        })
        .await;
        assert!(seen.starts_with("HTTP/1.1 200"), "{seen}");
        let initial = events
            .iter()
            .take_while(|e| e["type"] != "synchronized")
            .filter(|e| e["threadId"] != MARKER)
            .cloned()
            .collect();
        let markers = events
            .iter()
            .filter(|e| e["type"] == "turn_finished" && e["threadId"] == MARKER)
            .count();
        let taken = events.len();
        (
            Self {
                stream,
                seen,
                taken,
                markers,
            },
            initial,
        )
    }

    /// Runs one marker turn and returns every other event the stream sent before it.
    async fn drain(&mut self, server: &Server, marker: &mut u32) -> Vec<Value> {
        // Start the socket read deadline only once the engine has finished this turn.
        server.marker(marker).await;
        let want = self.markers + 1;
        let events = read_events(&mut self.stream, &mut self.seen, |e| {
            e.iter()
                .filter(|e| e["type"] == "turn_finished" && e["threadId"] == MARKER)
                .count()
                >= want
        })
        .await;
        self.markers = want;
        let end = events
            .iter()
            .enumerate()
            .filter(|(_, e)| e["type"] == "turn_finished" && e["threadId"] == MARKER)
            .nth(want - 1)
            .map(|(i, _)| i)
            .unwrap();
        let out = events[self.taken..end]
            .iter()
            .filter(|e| e["threadId"] != MARKER)
            .cloned()
            .collect();
        self.taken = end + 1;
        out
    }
}

/// A thread whose turn hangs, and its session's event sender.
struct Live {
    thread: &'static str,
    run: String,
    node: String,
    events: mpsc::WeakSender<ProviderEvent>,
}

impl Server {
    /// The thread's projection, as committed.
    async fn projection(&self, thread: &str) -> Value {
        self.engine
            .thread_snapshot(thread.to_owned().into())
            .await
            .ok()
            .unwrap()
            .unwrap()["projection"]
            .clone()
    }

    /// Waits until `field` of the thread's latest shell row is `want`.
    async fn wait_shell(&self, thread: &str, field: &str, want: &str) {
        for _ in 0..500 {
            let shell = self.engine.shell_snapshot().await.ok().unwrap();
            if shell["threads"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["id"] == thread && t[field] == want)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("thread {thread} never had {field} {want}");
    }

    /// Waits until the engine committed the request or secret `id` in `status`.
    async fn wait_committed(&self, thread: &str, kind: &str, id: &str, status: &str) {
        for _ in 0..500 {
            let projection = self.projection(thread).await;
            let committed = projection[kind]
                .as_array()
                .into_iter()
                .flatten()
                .any(|row| row["id"] == id && row["status"] == status);
            if committed {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "{kind} {id} of {thread} never became {status}: {}",
            self.projection(thread).await[kind]
        );
    }

    /// Starts a turn that hangs on `thread` and takes its session's event sender.
    async fn live(&self, thread: &'static str) -> Live {
        self.create(thread).await;
        self.send(thread, 1, "hang").await;
        self.wait_shell(thread, "status", "running").await;
        let events = conn_support::lock(&self.fake.last_events)
            .clone()
            .expect("the thread's session");
        let projection = self.projection(thread).await;
        let run = projection["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["status"] == "running")
            .unwrap()
            .clone();
        Live {
            thread,
            run: run["id"].as_str().unwrap().to_owned(),
            node: run["rootNodeId"].as_str().unwrap().to_owned(),
            events,
        }
    }

    /// Finish a turn on the marker thread before checking what reached the stream.
    async fn marker(&self, marker: &mut u32) {
        *marker += 1;
        self.send(MARKER, *marker, "silent").await;
        self.wait_shell(MARKER, "status", "completed").await;
    }
}

impl Live {
    /// Sends a typed provider event for request `id` and waits until it is committed.
    async fn request(&self, server: &Server, id: &str, kind: &str, status: &str) {
        let now = conn_support::time::now_iso();
        let resolved = if status == "pending" {
            Value::Null
        } else {
            json!(now)
        };
        let event: ProviderEvent = serde_json::from_value(json!({
            "type": "runtime_request.updated",
            "runtimeRequest": {
                "id": id, "nodeId": self.node, "providerTurnId": null,
                "nativeRequestRef": null, "kind": kind, "status": status,
                "responseCapability": {"type": "message"},
                "createdAt": now, "resolvedAt": resolved,
            },
        }))
        .unwrap();
        self.events.upgrade().unwrap().send(event).await.unwrap();
        server
            .wait_committed(self.thread, "runtimeRequests", id, status)
            .await;
    }

    /// Records the secret card `id` in `state` (`pending`, `saved`) and waits for it.
    async fn secret(&self, server: &Server, id: &str, state: &str) {
        server
            .engine
            .record_secret_request(json!({
                "commandId": format!("{id}:{state}"), "threadId": self.thread,
                "runId": self.run, "nodeId": self.node, "turnItemId": id,
                "label": "Synthetic label", "reason": "Synthetic reason",
                "url": null, "placeholder": null, "delivery": null, "secretStatus": state,
            }))
            .await
            .unwrap();
        let status = if state == "pending" {
            "waiting"
        } else {
            "completed"
        };
        server
            .wait_committed(self.thread, "turnItems", id, status)
            .await;
    }
}

/// A server, a marker thread, `t1` hanging in a turn and an open stream.
async fn setup() -> (Server, Live, Events, u32) {
    // Marker turns exercise event ordering. A plain project avoids running Git
    // checkpoints for every marker while the route tests compete for CPU.
    let dir = TempDir::new();
    let root = dir.0.join("project");
    std::fs::create_dir(&root).unwrap();
    let server = serve_in(dir, root).await;
    server.create(MARKER).await;
    let mut marker = 0;
    server.marker(&mut marker).await;
    let t1 = server.live("t1").await;
    let (mut events, _) = Events::open(&server).await;
    // The stream is live: a marker comes through.
    events.drain(&server, &mut marker).await;
    (server, t1, events, marker)
}

#[tokio::test(flavor = "current_thread")]
async fn a_question_then_an_approval_answered_question_first() {
    let (server, t1, mut events, mut marker) = setup().await;

    t1.request(&server, Q, "user_input", "pending").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("waiting_for_input", "t1", Q)]);
    assert_eq!(got[0]["kind"], "input");
    assert_eq!(got[0]["eventId"], format!("t1:waiting_for_input:{Q}"));

    // The approval shows over the question: a wait for P, and Q stays open.
    t1.request(&server, P, "command", "pending").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("waiting_for_input", "t1", P)]);
    assert_eq!(got[0]["kind"], "approval");

    // Q is answered behind P: the shell still shows P, and Q resolves once.
    t1.request(&server, Q, "user_input", "resolved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", Q)]);
    assert_eq!(got[0]["eventId"], format!("t1:input_resolved:{Q}"));

    t1.request(&server, P, "command", "resolved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", P)]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_question_then_an_approval_answered_approval_first() {
    let (server, t1, mut events, mut marker) = setup().await;

    t1.request(&server, Q, "user_input", "pending").await;
    t1.request(&server, P, "command", "pending").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(
        step(&got),
        [
            ev("waiting_for_input", "t1", Q),
            ev("waiting_for_input", "t1", P)
        ]
    );

    // P is answered: the shell shows Q again. Q was never closed, so it is not announced again.
    t1.request(&server, P, "command", "resolved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", P)]);

    t1.request(&server, Q, "user_input", "resolved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", Q)]);
}

#[tokio::test(flavor = "current_thread")]
async fn an_approval_then_a_question_behind_it() {
    let (server, t1, mut events, mut marker) = setup().await;

    t1.request(&server, P, "command", "pending").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("waiting_for_input", "t1", P)]);

    // Q arrives behind P: the shell keeps showing P, and Q gets its own wait.
    t1.request(&server, Q, "user_input", "pending").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("waiting_for_input", "t1", Q)]);
    assert_eq!(got[0]["kind"], "input");

    // Q is answered while hidden; no display change, still one resolution.
    t1.request(&server, Q, "user_input", "resolved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", Q)]);

    t1.request(&server, P, "command", "resolved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", P)]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_reconnect_shows_every_open_request() {
    let (server, t1, mut events, mut marker) = setup().await;
    let run = t1.run.clone();
    t1.request(&server, Q, "user_input", "pending").await;
    t1.request(&server, P, "command", "pending").await;
    events.drain(&server, &mut marker).await;

    let (_both, initial) = Events::open(&server).await;
    assert_eq!(
        step(&initial),
        [
            ev("turn_started", "t1", &run),
            ev("waiting_for_input", "t1", Q),
            ev("waiting_for_input", "t1", P),
        ]
    );
    assert!(initial.iter().all(|e| e["initial"] == true), "{initial:?}");

    // Only P open.
    t1.request(&server, Q, "user_input", "resolved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", Q)]);
    let (mut only_p, initial) = Events::open(&server).await;
    assert_eq!(
        step(&initial),
        [
            ev("turn_started", "t1", &run),
            ev("waiting_for_input", "t1", P)
        ]
    );
    assert_eq!(initial[1]["kind"], "approval");

    // Both streams see P close once.
    t1.request(&server, P, "command", "resolved").await;
    for stream in [&mut events, &mut only_p] {
        let got = stream.drain(&server, &mut marker).await;
        assert_eq!(step(&got), [ev("input_resolved", "t1", P)]);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn duplicates_and_removals_close_each_request_once() {
    let (server, t1, mut events, mut marker) = setup().await;
    t1.request(&server, Q, "user_input", "pending").await;
    t1.request(&server, P, "command", "pending").await;
    events.drain(&server, &mut marker).await;

    // The provider repeats both notifications: nothing new.
    t1.request(&server, Q, "user_input", "pending").await;
    t1.request(&server, P, "command", "pending").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), Step::new());

    // Q is dropped without an answer behind P, then the drop is repeated.
    t1.request(&server, Q, "user_input", "cancelled").await;
    t1.request(&server, Q, "user_input", "cancelled").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", Q)]);

    t1.request(&server, P, "command", "expired").await;
    t1.request(&server, P, "command", "expired").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", P)]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_second_thread_keeps_its_own_requests() {
    let (server, t1, mut events, mut marker) = setup().await;
    let t2 = server.live("t2").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("turn_started", "t2", &t2.run)]);

    // The same request IDs on both threads.
    t1.request(&server, Q, "user_input", "pending").await;
    t2.request(&server, Q, "user_input", "pending").await;
    t2.request(&server, P, "command", "pending").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(
        step(&got),
        [
            ev("waiting_for_input", "t1", Q),
            ev("waiting_for_input", "t2", Q),
            ev("waiting_for_input", "t2", P),
        ]
    );
    assert_eq!(got[1]["eventId"], format!("t2:waiting_for_input:{Q}"));

    t1.request(&server, Q, "user_input", "resolved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", Q)]);

    t2.request(&server, Q, "user_input", "resolved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t2", Q)]);

    t2.request(&server, P, "command", "resolved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t2", P)]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_waiting_secret_over_a_question() {
    let (server, t1, mut events, mut marker) = setup().await;
    t1.request(&server, Q, "user_input", "pending").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("waiting_for_input", "t1", Q)]);

    // The newer secret shows over the question; both stay open.
    t1.secret(&server, S, "pending").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("waiting_for_input", "t1", S)]);
    assert_eq!(got[0]["kind"], "input");

    let (_reader, initial) = Events::open(&server).await;
    assert_eq!(
        step(&initial),
        [
            ev("turn_started", "t1", &t1.run),
            ev("waiting_for_input", "t1", Q),
            ev("waiting_for_input", "t1", S),
        ]
    );

    t1.secret(&server, S, "saved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", S)]);

    t1.request(&server, Q, "user_input", "resolved").await;
    let got = events.drain(&server, &mut marker).await;
    assert_eq!(step(&got), [ev("input_resolved", "t1", Q)]);
}
