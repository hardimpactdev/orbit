use std::os::unix::fs::PermissionsExt as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use ed25519_dalek::SigningKey;
use futures::StreamExt as _;
use orbit_proto::identity::Identity;

use super::*;
use crate::test_nats::Nats;

const ONE: &str = "7d9f1c1e-5b1a-4c57-9c1c-3b1f0e6a2d11";
const TWO: &str = "0a4c1b5e-93f0-4a07-8d43-5c4f7a1b2c3d";
const KEY: &str = "UAGENT";

fn hub() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

fn pinned() -> HubKey {
    HubKey::new(Some(hub().verifying_key().to_bytes()))
}

#[test]
fn an_agent_is_its_one_identity_or_else_its_name() {
    let is = |places: &[(&str, Option<&str>)]| {
        let wire = resolve("n1", places);
        wire.map(|wire| (wire.token, wire.named))
    };
    assert_eq!(
        is(&[("a", None), ("b", None)]).unwrap(),
        ("n1".into(), true)
    );
    for places in [
        [("a", Some(ONE)), ("b", None)],
        [("a", None), ("b", Some(ONE))],
        [("a", Some(ONE)), ("b", Some(ONE))],
    ] {
        assert_eq!(is(&places).unwrap(), (ONE.into(), false), "{places:?}");
    }
    let differ = is(&[("the settings", Some(ONE)), ("the state", Some(TWO))]).unwrap_err();
    let differ = differ.to_string();
    assert!(
        differ.contains("the settings") && differ.contains("the state"),
        "{differ}"
    );
    for wrong in ["n1", "", &ONE.to_uppercase()] {
        assert!(is(&[("a", Some(wrong))]).is_err(), "{wrong:?}");
    }
}

#[test]
fn an_identity_is_stored_privately_and_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("node_id");
    assert_eq!(load(&path).unwrap(), None);
    assert!(store(&path, "n1").is_err());
    assert!(!path.exists());

    store(&path, ONE).unwrap();
    assert_eq!(load(&path).unwrap().as_deref(), Some(ONE));
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // The same again, as after a crash before the restart, and never another.
    store(&path, ONE).unwrap();
    assert!(store(&path, TWO).is_err());
    assert_eq!(load(&path).unwrap().as_deref(), Some(ONE));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    std::fs::write(&path, "damaged").unwrap();
    assert!(load(&path).is_err());
    assert!(store(&path, ONE).is_err());
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("elsewhere", &path).unwrap();
    assert!(load(&path).is_err());
}

async fn offline(hub_key: HubKey) -> Mover {
    let client = async_nats::ConnectOptions::new()
        .retry_on_initial_connect()
        .connect("nats://127.0.0.1:1")
        .await
        .unwrap();
    mover(client, hub_key)
}

fn mover(client: async_nats::Client, hub_key: HubKey) -> Mover {
    Mover {
        client,
        prefix: "alt".into(),
        node: "n1".into(),
        nats_key: KEY.into(),
        hub_key,
    }
}

fn answered(identity: Identity) -> Vec<u8> {
    serde_json::to_vec(&Reply::Identity(identity)).unwrap()
}

/// Only what the pinned Hub signed for this agent and this question names it.
#[tokio::test]
async fn an_answer_counts_only_with_the_pinned_hubs_signature() {
    let agent = offline(pinned()).await;
    let request = Request::new();
    let read = |answer: Vec<u8>| agent.read(&request, &answer);
    let signed = |key: &SigningKey, request: &Request, node: &str, nats: &str| {
        answered(Identity::sign(key, request, node, nats, ONE.into()))
    };
    assert_eq!(
        read(signed(&hub(), &request, "n1", KEY)),
        Asked::Identity(ONE.into())
    );
    let stranger = SigningKey::from_bytes(&[8; 32]);
    let unsigned = Identity {
        node_id: ONE.into(),
        signature: String::new(),
    };
    for (what, answer) in [
        ("another Hub", signed(&stranger, &request, "n1", KEY)),
        (
            "another question",
            signed(&hub(), &Request::new(), "n1", KEY),
        ),
        ("another node", signed(&hub(), &request, "n2", KEY)),
        ("another key", signed(&hub(), &request, "n1", "UOTHER")),
        ("no signature", answered(unsigned.clone())),
        ("no answer", b"synthetic-secret".to_vec()),
    ] {
        let Asked::Unanswered(why) = read(answer) else {
            panic!("{what} counts");
        };
        assert!(!why.contains("synthetic-secret"));
    }
    let refused = |code: &str| {
        let refused = Reply::Refused {
            code: code.into(),
            message: "synthetic-secret".into(),
        };
        read(serde_json::to_vec(&refused).unwrap())
    };
    assert_eq!(refused(BUSY), Asked::Busy);
    for code in [UNAVAILABLE, identity::REFUSED, "anything"] {
        let Asked::Unanswered(why) = refused(code) else {
            panic!("{code} counts");
        };
        assert!(!why.contains("synthetic-secret"));
    }

    // Without a pinned key the agent takes what its broker brings, but nothing else than an identity.
    let agent = offline(HubKey::default()).await;
    let read = |answer: Vec<u8>| agent.read(&request, &answer);
    assert_eq!(read(answered(unsigned)), Asked::Identity(ONE.into()));
    let named = Identity {
        node_id: "n2".into(),
        signature: String::new(),
    };
    assert!(matches!(read(answered(named)), Asked::Unanswered(_)));
}

/// An earlier Orbit.app enrolls a Mac without its identity. The agent asks the Hub, and takes only what is about its node.
#[tokio::test]
async fn an_enrollment_without_an_identity_asks_the_hub() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let ask = async |status: &str, body: serde_json::Value| {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub = format!("http://{}", listener.local_addr().unwrap());
        let body = body.to_string();
        let answer = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let read = stream.read(&mut request).await.unwrap();
            stream.write_all(answer.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
            String::from_utf8_lossy(&request[..read]).into_owned()
        };
        let (answer, request) = tokio::join!(whoami(&hub, None, "mac"), serve);
        assert!(
            request.starts_with("GET /api/v1/nodes/whoami HTTP/1.1"),
            "{request}"
        );
        answer
    };
    let about = |data: serde_json::Value| serde_json::json!({"data": data});
    let mine = about(serde_json::json!({"id": ONE, "node": "mac"}));
    assert_eq!(ask("200 OK", mine.clone()).await, Ok(Some(ONE.into())));
    // A Hub from before identities.
    let former = about(serde_json::json!({"node": "mac"}));
    assert_eq!(ask("200 OK", former).await, Ok(None));
    for (status, body) in [
        ("403 Forbidden", mine),
        (
            "200 OK",
            about(serde_json::json!({"id": ONE, "node": "another"})),
        ),
        (
            "200 OK",
            about(serde_json::json!({"id": "mac", "node": "mac"})),
        ),
        ("200 OK", serde_json::json!("synthetic-secret")),
    ] {
        let refused = ask(status, body.clone()).await.unwrap_err();
        assert!(refused.starts_with("node.identity_unavailable"), "{body}");
        assert!(!refused.contains("synthetic-secret"), "{refused}");
    }
}

/// The agent asks only while it is idle, again while the Hub says that its node is not, and stores the identity once. What it
/// cannot store ends it.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_agent_moves_once_its_work_is_done() {
    let nats = Nats::start().await;
    let hub_end = async_nats::connect(&nats.url).await.unwrap();
    let mut asked = hub_end
        .subscribe(identity::subject("alt", "*"))
        .await
        .unwrap();
    hub_end.flush().await.unwrap();
    let answers = AtomicUsize::new(0);
    let serve = async {
        while let Some(question) = asked.next().await {
            assert_eq!(question.subject.as_str(), "alt.agent.n1.migrate_identity");
            let request: Request = serde_json::from_slice(&question.payload).unwrap();
            let answer = if answers.fetch_add(1, Ordering::SeqCst) == 0 {
                let busy = Reply::Refused {
                    code: BUSY.into(),
                    message: String::new(),
                };
                serde_json::to_vec(&busy).unwrap()
            } else {
                answered(Identity::sign(&hub(), &request, "n1", KEY, ONE.into()))
            };
            hub_end
                .publish(question.reply.unwrap(), answer.into())
                .await
                .unwrap();
        }
    };
    let agent = mover(async_nats::connect(&nats.url).await.unwrap(), pinned());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("node_id");
    let looked = Mutex::new(Vec::new());
    let idle = || async {
        looked.lock().unwrap().push(answers.load(Ordering::SeqCst));
    };
    let moved = move_to_identity(&agent, &idle, |id| store(&path, id));
    let moved = tokio::select! {
        moved = moved => moved,
        () = serve => panic!("the questions ended"),
    };
    assert_eq!(moved.unwrap(), ONE);
    assert_eq!(load(&path).unwrap().as_deref(), Some(ONE));
    assert_eq!(*looked.lock().unwrap(), [0, 1], "before each question");

    // It is another node's by now, or the disk is full: the agent does not go on as if it had it.
    let mut asked = hub_end
        .subscribe(identity::subject("alt", "*"))
        .await
        .unwrap();
    hub_end.flush().await.unwrap();
    let serve = async {
        let question = asked.next().await.unwrap();
        let request: Request = serde_json::from_slice(&question.payload).unwrap();
        let answer = answered(Identity::sign(&hub(), &request, "n1", KEY, TWO.into()));
        hub_end
            .publish(question.reply.unwrap(), answer.into())
            .await
            .unwrap();
        std::future::pending::<()>().await;
    };
    let refused = move_to_identity(&agent, &idle, |id| store(&path, id));
    let refused = tokio::select! {
        refused = refused => refused,
        () = serve => unreachable!(),
    };
    assert!(refused.is_err());
    assert_eq!(load(&path).unwrap().as_deref(), Some(ONE));
}
