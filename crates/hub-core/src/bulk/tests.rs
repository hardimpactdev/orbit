use orbit_bulk::ticket::Verified;

use super::*;

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

async fn node(name: &str, wireguard: &str, lan: Option<&str>) {
    db::insert_node(name, wireguard, &[], Utc::now())
        .await
        .unwrap();
    db::sql("UPDATE nodes SET wireguard_ip = ?2, lan_ip = ?3 WHERE name = ?1")
        .unwrap()
        .bind(name)
        .bind(wireguard)
        .bind(lan)
        .statement()
        .await
        .unwrap();
}

async fn checked(SignedTicket(ticket): &SignedTicket) -> Verified {
    let key = db::hub_key::signing_key().await.unwrap();
    let public = key.verifying_key().to_bytes();
    Verified::check(ticket, Some(&public), orbit_bulk::now()).unwrap()
}

fn artifact<'a>(source: &'a str, dest: &'a str) -> PeerArtifact<'a> {
    PeerArtifact {
        kind: Kind::InstanceExport,
        name: "transfer-0001",
        sha256: SHA,
        bytes: 9,
        source,
        dest,
    }
}

#[test]
fn the_settings_name_the_hub_by_its_serving_address() {
    let vars = |pairs: &'static [(&'static str, &'static str)]| {
        Settings::from_vars(
            move |name| {
                let found = pairs.iter().find(|(key, _)| *key == name)?;
                Some(found.1.to_owned())
            },
            Some("10.0.0.1".parse().unwrap()),
        )
    };
    let plain = vars(&[]).unwrap();
    assert_eq!(plain.endpoint, Some("10.0.0.1:4461".parse().unwrap()));
    assert_eq!(plain.listen, "10.0.0.1:4461".parse().unwrap());
    let elsewhere = vars(&[("ORBIT_BULK_ENDPOINT", "192.168.6.1:4461")]).unwrap();
    assert_eq!(elsewhere.listen, "0.0.0.0:4461".parse().unwrap());
    let set = vars(&[("ORBIT_BULK_LISTEN", "10.0.0.1:5000")]).unwrap();
    assert_eq!(set.endpoint, Some("10.0.0.1:5000".parse().unwrap()));
    assert!(vars(&[("ORBIT_BULK_ENDPOINT", "hub")]).is_err());
}

#[laravel::test(app = crate::testing::testing)]
async fn a_peer_ticket_names_the_lan_before_wireguard(app: laravel::Application) {
    let state = (*crate::testing::state(&app).await).clone();
    node("a", "10.44.0.1", Some("192.168.6.1")).await;
    node("b", "10.44.0.2", Some("192.168.6.2")).await;
    node("far", "10.44.0.3", None).await;
    let offer = peer_offer(&state, artifact("a", "b"), "instance.transfer")
        .await
        .unwrap();
    let ticket = checked(&offer.ticket).await;
    let at = |ip: &str| format!("{ip}:4460").parse::<SocketAddr>().unwrap();
    assert_eq!(ticket.peer_endpoints, [at("192.168.6.1"), at("10.44.0.1")]);
    assert_eq!(offer.from.len(), 2);
    assert_eq!(
        (&ticket.source, &ticket.dest),
        (
            &Principal::Node(crate::testing::wire("a").await),
            &Principal::Node(crate::testing::wire("b").await)
        )
    );
    assert_eq!((ticket.sha256.as_deref(), ticket.max_bytes), (Some(SHA), 9));

    let offer = peer_offer(&state, artifact("a", "far"), "instance.transfer")
        .await
        .unwrap();
    assert_eq!(
        checked(&offer.ticket).await.peer_endpoints,
        [at("10.44.0.1")]
    );
    assert_eq!(offer.from, ["10.44.0.3".parse::<Ipv4Addr>().unwrap()]);

    // Without a tunnel, a private host address is the way to a node; a public one is none.
    db::insert_node("plain", "10.0.0.7", &[], Utc::now())
        .await
        .unwrap();
    db::insert_node("public", "203.0.113.7", &[], Utc::now())
        .await
        .unwrap();
    assert_eq!(
        addresses("a", "plain").await.unwrap(),
        ["10.0.0.7".parse::<Ipv4Addr>().unwrap()]
    );
    assert!(addresses("a", "public").await.unwrap().is_empty());

    let error = peer_offer(&state, artifact("public", "a"), "instance.transfer")
        .await
        .unwrap_err();
    assert_eq!(error.code(), "bulk.no_path");
}

/// The Hub believes no size a source reports past what its kind of artifact holds.
#[laravel::test(app = crate::testing::testing)]
async fn an_oversized_artifact_gets_no_ticket(app: laravel::Application) {
    let state = (*crate::testing::state(&app).await).clone();
    node("a", "10.44.0.1", None).await;
    node("b", "10.44.0.2", None).await;
    for (kind, family) in [
        (Kind::InstanceExport, "instance.transfer"),
        (Kind::DatabaseServerArchive, "database.server_transfer"),
    ] {
        let sized = |bytes| PeerArtifact {
            kind,
            bytes,
            ..artifact("a", "b")
        };
        let most = kind.max_bytes();
        peer_offer(&state, sized(most), family).await.unwrap();
        let error = peer_offer(&state, sized(most + 1), family)
            .await
            .unwrap_err();
        assert_eq!(error.code(), format!("{family}_too_large"));
    }
}

/// A node gets a certificate for its own name and tickets for its own artifacts, whatever it asks.
#[laravel::test(app = crate::testing::testing)]
async fn a_node_gets_only_its_own_certificate_and_tickets(app: laravel::Application) {
    let state = (*crate::testing::state(&app).await).clone();
    let ask = async |node: &str, request: Request| answer(Some(&state), node, node, request).await;
    let key = NodeKey::generate().unwrap();
    let certify = Request::Certify {
        public_key: key.public_pem(),
    };
    let Reply::Certificate { certificate, root } = ask("a", certify).await else {
        panic!("a node gets its certificate");
    };
    key.certified(&certificate, &root).unwrap();
    let der = pem::parse(&certificate).unwrap().into_contents();
    let chain = [der.into()];
    assert!(Principal::Node("a".into()).presented(Some(&chain)));
    assert!(!Principal::Node("b".into()).presented(Some(&chain)));
    assert!(!Principal::Hub.presented(Some(&chain)));

    let (place, kind) = (Place::In("a"), Kind::DatabaseDump);
    let dump = &mut &b"dump"[..];
    state
        .artifacts
        .put(place, "dump-0001.sql", kind, dump, 9)
        .await
        .unwrap();
    state
        .artifacts
        .expect("a", "sign-out-1", Kind::MacosSigning, 50, true)
        .unwrap();
    let wants = |artifact: &str, direction| Request::Ticket {
        artifact: artifact.into(),
        direction,
    };
    let Reply::Ticket { ticket } = ask("a", wants("dump-0001.sql", Direction::Download)).await
    else {
        panic!("a node gets the ticket for what is kept for it");
    };
    let ticket = checked(&ticket).await;
    assert_eq!((ticket.mode, ticket.max_bytes), (Mode::HubDownload, 4));
    assert_eq!(ticket.dest, Principal::Node("a".into()));
    let Reply::Ticket { ticket } = ask("a", wants("sign-out-1", Direction::Upload)).await else {
        panic!("a node gets the ticket for what is expected from it");
    };
    let ticket = checked(&ticket).await;
    assert_eq!(
        (ticket.mode, ticket.max_bytes, ticket.write_once),
        (Mode::HubUpload, 50, true)
    );

    for (node, request) in [
        ("b", wants("dump-0001.sql", Direction::Download)),
        ("a", wants("dump-0001.sql", Direction::Upload)),
        ("b", wants("sign-out-1", Direction::Upload)),
        ("a", wants("../a/dump-0001.sql", Direction::Download)),
    ] {
        assert!(
            matches!(ask(node, request).await, Reply::Refused { .. }),
            "{node}"
        );
    }
}

/// The archive that the Hub stages for one delivery Mac is for that Mac alone, as exactly what was staged, and for nobody once the
/// delivery took it back.
#[laravel::test(app = crate::testing::testing)]
async fn a_staged_ios_archive_opens_for_its_own_mac_until_it_is_taken_back(
    app: laravel::Application,
) {
    use crate::objects::{discard, stage_for_node};

    let state = (*crate::testing::state(&app).await).clone();
    node("a", "10.44.0.1", None).await;
    node("b", "10.44.0.2", None).await;
    let asks = async |node: &str| {
        let id = db::node_ids::require(node).await.unwrap().to_string();
        let request = Request::Ticket {
            artifact: "ios-in-0001".into(),
            direction: Direction::Download,
        };
        answer(Some(&state), &id, &id, request).await
    };
    let (carrier, kind) = (Carrier::Bulk, Kind::IosDelivery);
    let archive = &mut &b"unsigned"[..];
    let staged = stage_for_node(&state, carrier, "a", "ios-in-0001", kind, archive, 9).await;
    let staged = staged.unwrap();

    let Reply::Ticket { ticket } = asks("a").await else {
        panic!("the Mac gets the ticket for its archive");
    };
    let ticket = checked(&ticket).await;
    assert_eq!((ticket.kind, ticket.mode), (kind, Mode::HubDownload));
    assert_eq!(ticket.sha256.as_deref(), Some(&*staged.sha256));
    assert_eq!((ticket.max_bytes, staged.bytes), (8, 8));
    let own = db::node_ids::require("a").await.unwrap().to_string();
    assert_eq!(ticket.dest, Principal::Node(own));
    assert!(matches!(asks("b").await, Reply::Refused { .. }));

    discard(&state, carrier, Place::In("a"), "ios-in-0001").await;
    assert!(matches!(asks("a").await, Reply::Refused { .. }));
}

#[laravel::test(app = crate::testing::testing)]
async fn only_the_orders_that_configure_a_node_carry_the_hub_key(app: laravel::Application) {
    let state = crate::testing::state(&app).await;
    let key = db::hub_key::public_key().await.unwrap();
    for kind in action::ALL {
        let mut params = json!({"roles": []});
        configure_order(&state, "a", kind, &mut params)
            .await
            .unwrap();
        let expected = if matches!(*kind, action::NODE_CONVERGE | action::ROLE_ADD) {
            json!({"roles": [], "hub_public_key": key})
        } else {
            json!({"roles": []})
        };
        assert_eq!(params, expected, "{kind}");
    }
}

/// Only a node whose agent says it takes the Hub's origin is sent it, and only what the Hub is configured with.
#[laravel::test(app = crate::testing::testing)]
async fn the_orders_that_configure_a_node_carry_the_hub_url_only_to_an_agent_that_takes_it(
    app: laravel::Application,
) {
    const URL: &str = "https://hub.example.com:8443";
    let mut state = (*crate::testing::state(&app).await).clone();
    for (node, capabilities) in [
        ("old", orbit_proto::CAPABILITIES),
        ("able", &[orbit_proto::HUB_URL_CAPABILITY][..]),
    ] {
        let known = orbit_proto::state::KnownRoles {
            capabilities: capabilities.iter().map(|&c| c.to_owned()).collect(),
            ..Default::default()
        };
        state.node_states.record_known_roles(node, known);
    }
    for configured in [None, Some(URL)] {
        state.hub_url = configured.map(Into::into);
        for node in ["old", "able", "unheard"] {
            for kind in action::ALL {
                let mut params = json!({"roles": []});
                configure_order(&state, node, kind, &mut params)
                    .await
                    .unwrap();
                let configures = matches!(*kind, action::NODE_CONVERGE | action::ROLE_ADD);
                let wanted = configured.filter(|_| configures && node == "able");
                let sent = params.get("hub_url").and_then(serde_json::Value::as_str);
                assert_eq!(sent, wanted, "{kind} to {node}");
            }
        }
    }
}

/// A Hub that serves its lane as it does from its start, on a free loopback port.
async fn serving(app: &laravel::Application) -> AppState {
    let mut state = (*crate::testing::state(app).await).clone();
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    state.bulk = Settings {
        listen: address,
        endpoint: Some(address),
    };
    laravel::task::spawn(serve(state.clone()));
    let open = async {
        while tokio::net::TcpStream::connect(address).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), open)
        .await
        .expect("the listener opens");
    state
}

/// A key of node `a`, with the certificate the Hub gives it now and the root that comes with it.
async fn certified(state: &AppState) -> (NodeKey, String, String) {
    certified_as(state, "a", "a").await
}

/// A key of the node `id`, with the certificate for it as `node`.
pub(crate) async fn certified_as(
    state: &AppState,
    node: &str,
    id: &str,
) -> (NodeKey, String, String) {
    let key = NodeKey::generate().unwrap();
    let request = Request::Certify {
        public_key: key.public_pem(),
    };
    let Reply::Certificate { certificate, root } = answer(Some(state), node, id, request).await
    else {
        panic!("a node gets its certificate");
    };
    (key, certificate, root)
}

async fn hub_ticket_for_a(state: &AppState, artifact: &str, direction: Direction) -> Verified {
    hub_ticket_for(state, ("a", "a"), artifact, direction).await
}

/// The ticket that the node `id` gets as `node`.
pub(crate) async fn hub_ticket_for(
    state: &AppState,
    (node, id): (&str, &str),
    artifact: &str,
    direction: Direction,
) -> Verified {
    let request = Request::Ticket {
        artifact: artifact.into(),
        direction,
    };
    let Reply::Ticket { ticket } = answer(Some(state), node, id, request).await else {
        panic!("a node gets its ticket");
    };
    checked(&ticket).await
}

/// Node `a` downloads what the Hub keeps for it and uploads what the Hub expects from it, under names that end in `run`.
async fn moves_both_ways(state: &AppState, identity: &Identity, run: &str) {
    moves_both_ways_as(state, ("a", "a"), identity, run).await;
}

/// [`moves_both_ways`] for the node `id`, which is `node` for the lane.
pub(crate) async fn moves_both_ways_as(
    state: &AppState,
    (node, id): (&str, &str),
    identity: &Identity,
    run: &str,
) {
    use orbit_bulk::staging::Shelf;

    let me = Principal::Node(node.into());
    let dir = tempfile::tempdir().unwrap();
    let shelf = Shelf::new(dir.path().to_owned());
    let (dump, bundle) = (format!("dump-{run}"), format!("bundle-{run}"));
    let (place, kind) = (Place::In(id), Kind::DatabaseDump);
    let kept = state
        .artifacts
        .put(place, &dump, kind, &mut &b"dump"[..], 9)
        .await
        .unwrap();
    let download = hub_ticket_for(state, (node, id), &dump, Direction::Download).await;
    let sink = shelf.incoming(&dump, kept.clone()).unwrap();
    let pulled = lane::pull(&download, &me, &kept, identity, sink);
    let (sink, _) = tokio::time::timeout(Duration::from_secs(20), pulled)
        .await
        .expect("the download ends")
        .unwrap();
    assert_eq!(std::fs::read(sink.path()).unwrap(), b"dump");

    state
        .artifacts
        .expect(id, &bundle, Kind::TaskBundle, 9, false)
        .unwrap();
    let upload = hub_ticket_for(state, (node, id), &bundle, Direction::Upload).await;
    let open = || std::fs::File::open(sink.path());
    let pushed = lane::push(&upload, &me, &kept, identity, open);
    tokio::time::timeout(Duration::from_secs(20), pushed)
        .await
        .expect("the upload ends")
        .unwrap();
    let taken = state.artifacts.take(id, &bundle, 9).await.unwrap();
    assert_eq!(taken, (b"dump".to_vec(), kept));
}

/// A listener nobody uses leaves the root to the operator, whose first import needs no replacement. The lane then works
/// under that root without a restart.
#[laravel::test(app = crate::testing::testing)]
async fn an_idle_listener_never_chooses_the_root(app: laravel::Application) {
    use tokio::io::AsyncReadExt as _;

    let state = serving(&app).await;
    // A connection that comes before there is a root is closed and makes none.
    let mut early = tokio::net::TcpStream::connect(state.bulk.listen)
        .await
        .unwrap();
    let mut byte = [0; 1];
    let closed = tokio::time::timeout(Duration::from_secs(20), early.read(&mut byte));
    assert!(matches!(
        closed.await.expect("it is closed"),
        Ok(0) | Err(_)
    ));
    assert_eq!(db::pki::root_certificate().await.unwrap(), None);

    let chosen = pki::new_root(Utc::now()).unwrap();
    let summary = pki::import(&chosen.certificate, &chosen.key, false)
        .await
        .unwrap();
    assert_eq!(summary.source, "imported");
    let (key, certificate, root) = certified(&state).await;
    assert_eq!(root, summary.certificate);
    let identity = key.certified(&certificate, &root).unwrap();
    moves_both_ways(&state, &identity, "0001").await;
}

/// The first node that asks for a certificate needs a root, so the Hub makes it, and the listener that ran before takes it.
#[laravel::test(app = crate::testing::testing)]
async fn the_listener_takes_the_root_the_first_certificate_makes(app: laravel::Application) {
    let state = serving(&app).await;
    assert_eq!(db::pki::root_certificate().await.unwrap(), None);
    let (key, certificate, root) = certified(&state).await;
    assert_eq!(
        db::pki::root_certificate().await.unwrap(),
        Some(root.clone())
    );
    let identity = key.certified(&certificate, &root).unwrap();
    moves_both_ways(&state, &identity, "0001").await;
}

/// A replaced root counts from the next connection on, on both ends of it, without a restart.
#[laravel::test(app = crate::testing::testing)]
async fn a_running_listener_follows_a_replaced_root(app: laravel::Application) {
    let state = serving(&app).await;
    let (old_key, old_certificate, old_root) = certified(&state).await;
    let old = old_key.certified(&old_certificate, &old_root).unwrap();
    moves_both_ways(&state, &old, "0001").await;

    pki::generate(true).await.unwrap();
    let (key, certificate, root) = certified(&state).await;
    assert_ne!(root, old_root);
    let identity = key.certified(&certificate, &root).unwrap();
    moves_both_ways(&state, &identity, "0002").await;

    // The Hub proves itself under the new root alone.
    let address = state.bulk.listen;
    let hub = Principal::Hub;
    assert!(orbit_bulk::net::dial(address, &hub, &old).await.is_err());
    // It takes no certificate of the old one either, from a node that trusts the new root and holds a good ticket.
    let retired = old_key.certified(&old_certificate, &root).unwrap();
    let kind = Kind::DatabaseDump;
    let dump = &mut &b"dump"[..];
    state
        .artifacts
        .put(Place::In("a"), "dump-0003", kind, dump, 9)
        .await
        .unwrap();
    let ticket = hub_ticket_for_a(&state, "dump-0003", Direction::Download).await;
    let pull = json!({"pull": {"ticket": ticket.text()}});
    let answered = async |identity: &Identity| {
        let mut io = orbit_bulk::net::dial(address, &hub, identity).await?;
        orbit_bulk::net::send(&mut *io, &pull).await?;
        orbit_bulk::net::receive::<Value>(&mut *io, Duration::from_secs(10)).await
    };
    let offered = answered(&identity).await.unwrap();
    assert!(offered.get("artifact").is_some(), "{offered}");
    assert!(answered(&retired).await.is_err());
}

/// The key of another Hub, as a node would report it.
fn other_key() -> String {
    "A".repeat(43)
}

/// The bulk lane takes every end: the capability and this Hub's own key. An end without either falls back to NATS, and an
/// end with another key ends the transfer, whatever the other one reports and in whichever order they are asked.
#[laravel::test(app = crate::testing::testing)]
async fn every_end_decides_what_carries_an_artifact(app: laravel::Application) {
    let state = (*crate::testing::state(&app).await).clone();
    let (own, other) = (db::hub_key::public_key().await.unwrap(), other_key());
    let ready = (true, Some(&*own));
    let ends = [
        (ready, Some(Carrier::Bulk)),
        // Upgraded, but not converged since.
        ((true, None), Some(Carrier::Nats)),
        ((false, Some(&*own)), Some(Carrier::Nats)),
        ((false, None), Some(Carrier::Nats)),
        ((true, Some(&*other)), None),
        ((false, Some(&*other)), None),
    ];
    // A node that never reported is as an old one.
    assert_eq!(carrier(&state, &["never"]).await.unwrap(), Carrier::Nats);
    for (a, alone) in ends {
        test_report(&state, "a", a.0, a.1);
        let one = carrier(&state, &["a"]).await;
        assert_eq!(one.as_ref().ok().copied(), alone, "{a:?}");
        assert_eq!(hub_carrier(&state, "a").await.ok(), alone, "{a:?}");
        for (b, other_end) in ends {
            test_report(&state, "b", b.0, b.1);
            let expected = match (alone, other_end) {
                (Some(Carrier::Bulk), Some(Carrier::Bulk)) => Some(Carrier::Bulk),
                (Some(_), Some(_)) => Some(Carrier::Nats),
                _ => None,
            };
            for nodes in [["a", "b"], ["b", "a"]] {
                match (carrier(&state, &nodes).await, expected) {
                    (Ok(chosen), Some(expected)) => assert_eq!(chosen, expected, "{a:?} {b:?}"),
                    (Err(error), None) => {
                        assert_eq!(error.code(), PIN_MISMATCH);
                        let shown = error.to_string();
                        assert!(!shown.contains(&own) && !shown.contains(&other), "{shown}");
                    }
                    (chosen, _) => panic!("{a:?} {b:?}: {chosen:?}"),
                }
            }
        }
    }

    // A Hub without an address for its lane says so to a ready node, and never uses NATS in the lane's place. What the
    // node reports counts first: another key is refused, and a node without the lane or a pin still gets NATS.
    let mut closed = state.clone();
    closed.bulk.endpoint = None;
    for (reported, expected) in [
        ((true, Some(&*own)), Err(NO_ENDPOINT)),
        ((true, None), Ok(Carrier::Nats)),
        ((false, Some(&*own)), Ok(Carrier::Nats)),
        ((true, Some(&*other)), Err(PIN_MISMATCH)),
    ] {
        test_report(&closed, "a", reported.0, reported.1);
        let chosen = hub_carrier(&closed, "a").await;
        let chosen = chosen.as_ref().copied().map_err(JobError::code);
        assert_eq!(chosen, expected, "{reported:?}");
    }
}

/// A source without a private address for the destination is refused before its export. One that may be under way is
/// asked all the same, and told that there is no path; its answer says what carried it.
#[laravel::test(app = crate::testing::testing)]
async fn only_an_export_that_may_be_under_way_needs_no_path(app: laravel::Application) {
    let state = (*crate::testing::state(&app).await).clone();
    for (name, host) in [("public", "203.0.113.7"), ("a", "10.0.0.7")] {
        db::insert_node(name, host, &[], Utc::now()).await.unwrap();
    }
    test_ready(&state, &["public", "a"]).await;
    let ask = async |source: &str, dest: &str, receipt: Option<Value>, under_way| {
        peer_carrier(&state, source, dest, receipt.as_ref(), under_way).await
    };
    let refused = ask("public", "a", None, false).await.unwrap_err();
    assert_eq!(refused.code(), NO_PATH);
    let named = |ask: Ask| {
        let mut params = json!({});
        ask.name_lane(&mut params);
        params
    };
    let asked = ask("public", "a", None, true).await.unwrap();
    assert_eq!(named(asked), json!({"carrier": "bulk", "peer_path": false}));
    for under_way in [false, true] {
        let asked = ask("a", "public", None, under_way).await.unwrap();
        assert_eq!(named(asked), json!({"carrier": "bulk"}));
    }
    for (receipt, carried) in [
        (json!({"sha256": SHA, "bytes": 9}), Carrier::Nats),
        (
            json!({"sha256": SHA, "bytes": 9, "carrier": "bulk"}),
            Carrier::Bulk,
        ),
    ] {
        let asked = ask("public", "a", Some(receipt), true).await.unwrap();
        assert_eq!(asked.carrier, carried);
    }
}

#[test]
fn a_ticket_refusal_is_told_by_its_code_alone() {
    for text in [
        "bulk.ticket_invalid",
        "bulk.ticket_invalid: another key signed it",
    ] {
        assert_eq!(ticket_refusal(text), Some(code::TICKET_INVALID));
    }
    for text in [
        "bulk.artifact_missing: gone",
        "bulk.ticket_invalidated",
        "",
        "tasks.bundle_failed",
    ] {
        assert_eq!(ticket_refusal(text), None, "{text}");
    }
}

fn with_agent() -> laravel::Application {
    crate::testing::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"artifact": "transfer-0001"})));
        state.bus = Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// The source waits up to a minute for its turn on the firewall before it can admit the destination, or shut it out again.
#[laravel::test(app = with_agent)]
async fn a_grant_that_waits_for_its_turn_is_not_given_up(app: laravel::Application) {
    let state = crate::testing::state(&app).await;
    node("a", "10.6.0.2", None).await;
    let agent = state.bus.agent().unwrap();
    db::record_seal_key("a", &agent.seal_key("a"))
        .await
        .unwrap();
    for kind in [action::BULK_OFFER, action::BULK_RELEASE] {
        agent.hold_kind(kind);
        let hub = AppState::clone(&state);
        let sent = laravel::task::spawn(async move {
            crate::operations::send_order_receipt_outcome(
                &hub,
                "a",
                kind,
                json!({}),
                format!("test-{kind}"),
            )
            .await
        });
        agent.wait_for_held_receipt().await;
        tokio::time::pause();
        tokio::time::advance(orbit_proto::firewall::confirm::TURN + Duration::from_secs(10)).await;
        tokio::time::resume();
        assert!(!sent.is_finished(), "{kind}");
        agent.hold(false);
        state.bus.release_held();
        let outcome = sent.await.unwrap().unwrap();
        assert!(
            matches!(outcome, crate::operations::OrderReceiptOutcome::Receipt(receipt) if receipt.ok),
            "{kind}"
        );
    }
}

/// The fleet's nodes come to the message bus one by one, while their agents still have their names on NATS. On the bus a node is
/// its identity: its certificate and every ticket it gets there say so, for the artifacts that the Hub keeps for it.
/// Its connection to NATS gets the same artifacts as the name, and neither gets anything as the other.
#[laravel::test(app = crate::testing::testing)]
async fn a_node_with_a_name_on_nats_moves_artifacts_as_its_identity_on_the_bus(
    app: laravel::Application,
) {
    use orbit_bulk::staging::Shelf;
    use orbit_bus_proto::fleet;

    use crate::live_bus::LiveBus;
    use crate::objects::{expect_from_node, stage_for_node, take_verified};

    let state = serving(&app).await;
    node("a", "10.44.0.1", None).await;
    node("b", "10.44.0.2", None).await;
    let bus = LiveBus::serving(&state).await;
    crate::objects::answer_nodes(&state, |_, _, _| {
        Box::pin(async { orbit_proto::github_credentials::Reply::Unavailable })
    });
    let agent = bus.join(&state, "a").await;
    for name in ["a", "b"] {
        db::node_wire::test_legacy(name, None).await;
    }
    let id = db::node_ids::require("a").await.unwrap().to_string();
    let over_bus = async |request: Request| -> Reply {
        let subject = fleet::to_hub(orbit_proto::ask::BULK, &id);
        let payload = serde_json::to_vec(&request).unwrap();
        let answer = agent
            .call(&subject, payload.into(), Duration::from_secs(20))
            .await;
        serde_json::from_slice(&answer.unwrap()).unwrap()
    };
    let over_nats = async |request: Request| answer(Some(&state), "a", &id, request).await;
    let certify = |key: &NodeKey| Request::Certify {
        public_key: key.public_pem(),
    };
    let ticket = |artifact: &str, direction| Request::Ticket {
        artifact: artifact.into(),
        direction,
    };

    let key = NodeKey::generate().unwrap();
    let Reply::Certificate { certificate, root } = over_bus(certify(&key)).await else {
        panic!("the node gets its certificate");
    };
    let identity = key.certified(&certificate, &root).unwrap();
    let me = Principal::Node(id.clone());
    let chain = [pem::parse(&certificate).unwrap().into_contents().into()];
    assert!(me.presented(Some(&chain)));
    assert!(!Principal::Node("a".into()).presented(Some(&chain)));

    let dir = tempfile::tempdir().unwrap();
    let shelf = Shelf::new(dir.path().to_owned());
    let limit = Duration::from_secs(20);
    // Also once the Hub started anew: a ticket from before still opens what it is for.
    for run in ["first", "restarted"] {
        let (dump, bundle) = (format!("dump-{run}"), format!("bundle-{run}"));
        let data = &mut &b"dump"[..];
        let staged = stage_for_node(
            &state,
            Carrier::Bulk,
            "a",
            &dump,
            Kind::DatabaseDump,
            data,
            9,
        );
        let written = staged.await.unwrap();
        let kept = orbit_bulk::staging::Stored {
            sha256: written.sha256,
            bytes: written.bytes,
        };
        expect_from_node(
            &state,
            Carrier::Bulk,
            "a",
            &bundle,
            Kind::TaskBundle,
            9,
            false,
        )
        .await
        .unwrap();
        let mut tickets = Vec::new();
        for (artifact, direction) in [(&dump, Direction::Download), (&bundle, Direction::Upload)] {
            let Reply::Ticket { ticket: named } = over_nats(ticket(artifact, direction)).await
            else {
                panic!("the connection to NATS gets its ticket");
            };
            let named = checked(&named).await;
            let end = |ticket: &Verified| match direction {
                Direction::Download => ticket.dest.clone(),
                Direction::Upload => ticket.source.clone(),
            };
            assert_eq!(end(&named), Principal::Node("a".into()));
            let Reply::Ticket { ticket } = over_bus(ticket(artifact, direction)).await else {
                panic!("the node gets its ticket on the bus");
            };
            let ticket = checked(&ticket).await;
            assert_eq!(end(&ticket), me);
            tickets.push(ticket);
        }
        if run == "restarted" {
            state.artifacts.close_name("a", &id);
            know_names(&state).await.unwrap();
        }
        let [download, upload] = &tickets[..] else {
            unreachable!()
        };
        let sink = shelf.incoming(&dump, kept.clone()).unwrap();
        let pulled = lane::pull(download, &me, &kept, &identity, sink);
        let (sink, _) = tokio::time::timeout(limit, pulled).await.unwrap().unwrap();
        assert_eq!(std::fs::read(sink.path()).unwrap(), b"dump");
        let open = || std::fs::File::open(sink.path());
        let pushed = lane::push(upload, &me, &kept, &identity, open);
        tokio::time::timeout(limit, pushed).await.unwrap().unwrap();
        let expected = crate::objects::Expected {
            bytes: kept.bytes,
            sha256: &kept.sha256,
        };
        let taken = take_verified(&state, Carrier::Bulk, "a", &bundle, expected, 9).await;
        assert_eq!(taken.unwrap(), b"dump");
    }

    // The connection to NATS moves the same way as the name, and nobody gets a ticket for a name that is not the node's.
    let (key, certificate, root) = certified_as(&state, "a", &id).await;
    let named = key.certified(&certificate, &root).unwrap();
    moves_both_ways_as(&state, ("a", &id), &named, "0001").await;
    let request = ticket("dump-first", Direction::Download);
    let stranger = answer(Some(&state), "b", &id, request).await;
    assert!(matches!(stranger, Reply::Refused { .. }));

    // Between two nodes the ticket names each as its own certificate does.
    for (source, dest) in [("a", "b"), ("b", "a")] {
        let offer = peer_offer(&state, artifact(source, dest), "instance.transfer").await;
        let ticket = checked(&offer.unwrap().ticket).await;
        let end = |node: &str| {
            if node == "a" {
                me.clone()
            } else {
                Principal::Node("b".into())
            }
        };
        assert_eq!(
            (ticket.source.clone(), ticket.dest.clone()),
            (end(source), end(dest))
        );
    }
}

/// A create that an earlier Hub began has its seed archive under the node's name, and this Hub hands it over again under the identity.
/// Once the node has it, neither is left, and nobody gets a ticket for it, before the node gives its name up and after.
#[laravel::test(app = crate::testing::testing)]
async fn a_discarded_seed_is_gone_from_the_name_and_the_identity(app: laravel::Application) {
    use crate::objects::{discard_seed, hand_over_seed};

    const SEED: &str = "seed-0001";
    let state = (*crate::testing::state(&app).await).clone();
    node("a", "10.44.0.2", None).await;
    db::node_wire::test_legacy("a", None).await;
    let id = db::node_ids::require("a").await.unwrap().to_string();
    test_ready(&state, &["a"]).await;
    let store = &state.artifacts;
    let data = &mut &b"seed"[..];
    let put = store.put(Place::SeedArchives, SEED, Kind::SeedArchive, data, 9);
    put.await.unwrap();
    store.link_seed("a", SEED).unwrap();
    know_names(&state).await.unwrap();
    let carried = hand_over_seed(&state, "a", SEED).await;
    assert_eq!(carried, Ok(Carrier::Bulk));
    let places = ["a", &id].map(|node| store.test_root().join("in").join(node).join(SEED));
    assert!(places.iter().all(|place| place.exists()), "{places:?}");
    for node in ["a", &id] {
        hub_ticket_for(&state, (node, &id), SEED, Direction::Download).await;
    }

    discard_seed(&state, Some(Carrier::Bulk), "a", SEED).await;
    assert!(places.iter().all(|place| !place.exists()), "{places:?}");
    assert!(store.open(Place::SeedArchives, SEED).is_err());
    for adopted in [false, true] {
        if adopted {
            store.adopt_node("a", &id).unwrap();
        }
        for node in ["a", &id] {
            let request = Request::Ticket {
                artifact: SEED.into(),
                direction: Direction::Download,
            };
            let Reply::Refused { code, .. } = answer(Some(&state), node, &id, request).await else {
                panic!("{node} gets a ticket for what is gone, adopted: {adopted}");
            };
            assert_eq!(code, orbit_bulk::code::MISSING, "{node} {adopted}");
        }
    }
}
