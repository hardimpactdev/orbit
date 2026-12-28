use orbit_bulk::ticket::Verified;

use super::*;
use crate::objects::Place;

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
        (&Principal::Node("a".into()), &Principal::Node("b".into()))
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
    let ask = async |node: &str, request: Request| answer(Some(&state), node, request).await;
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

#[laravel::test(app = crate::testing::testing)]
async fn only_the_orders_that_configure_a_node_carry_the_hub_key(_app: laravel::Application) {
    let key = db::hub_key::public_key().await.unwrap();
    for kind in action::ALL {
        let mut params = json!({"roles": []});
        configure_order(kind, &mut params).await.unwrap();
        let expected = if matches!(*kind, action::NODE_CONVERGE | action::ROLE_ADD) {
            json!({"roles": [], "hub_public_key": key})
        } else {
            json!({"roles": []})
        };
        assert_eq!(params, expected, "{kind}");
    }
}

/// The Hub's own listener: a node downloads what is kept for it and uploads what is expected from it, with tickets it
/// checks against the key it pinned.
#[laravel::test(app = crate::testing::testing)]
async fn a_node_moves_its_artifacts_through_the_hubs_listener(app: laravel::Application) {
    use orbit_bulk::staging::Shelf;

    let mut state = (*crate::testing::state(&app).await).clone();
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    state.bulk = Settings {
        listen: address,
        endpoint: Some(address),
    };
    let _served = open(&state).await.unwrap();

    let me = Principal::Node("a".into());
    let key = NodeKey::generate().unwrap();
    let certify = Request::Certify {
        public_key: key.public_pem(),
    };
    let Reply::Certificate { certificate, root } = answer(Some(&state), "a", certify).await else {
        panic!("a node gets its certificate");
    };
    let identity = key.certified(&certificate, &root).unwrap();
    let ticket = async |artifact: &str, direction| {
        let request = Request::Ticket {
            artifact: artifact.into(),
            direction,
        };
        let Reply::Ticket { ticket } = answer(Some(&state), "a", request).await else {
            panic!("a node gets its ticket");
        };
        checked(&ticket).await
    };

    let dir = tempfile::tempdir().unwrap();
    let shelf = Shelf::new(dir.path().to_owned());
    let kept = state
        .artifacts
        .put(
            Place::In("a"),
            "dump-0001",
            Kind::DatabaseDump,
            &mut &b"dump"[..],
            9,
        )
        .await
        .unwrap();
    let download = ticket("dump-0001", Direction::Download).await;
    let sink = shelf.incoming("dump-0001", kept.clone()).unwrap();
    let (sink, _) = lane::pull(&download, &me, &kept, &identity, sink)
        .await
        .unwrap();
    assert_eq!(std::fs::read(sink.path()).unwrap(), b"dump");

    state
        .artifacts
        .expect("a", "bundle-0001", Kind::TaskBundle, 9, false)
        .unwrap();
    let upload = ticket("bundle-0001", Direction::Upload).await;
    let open = || std::fs::File::open(sink.path());
    lane::push(&upload, &me, &kept, &identity, open)
        .await
        .unwrap();
    let taken = state.artifacts.take("a", "bundle-0001", 9).await.unwrap();
    assert_eq!(taken, (b"dump".to_vec(), kept));
}
