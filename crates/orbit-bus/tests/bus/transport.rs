use std::sync::Arc;
use std::time::Duration;

use orbit_bus_client::Credentials;
use orbit_bus_client::client::{Delivery, Event, Presence};
use orbit_bus_client::link::{Tuning, dial, server};
use orbit_bus_client::tls;
use orbit_bus_proto::{ALPN, Endpoint, Principal, code};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, pem::PemObject as _};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};

use crate::fleet::*;

/// Notices, calls and presence.
#[tokio::test(flavor = "multi_thread")]
async fn the_bus_carries_notices_calls_and_presence() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &[node("a")])).await;
    let mut presence = hub.watch_presence().await.unwrap();
    assert_eq!(presence.next().await.unwrap(), Event::Current);

    let a = fleet.connect(&node("a"), all(&bus)).await;
    let status = connected(&a).await;
    assert_eq!(
        (status.bus_id.as_str(), &status.principal),
        ("one", &node("a"))
    );
    let online = Presence {
        node: "a".into(),
        connection_id: Some(status.connection_id),
    };
    assert_eq!(presence.next().await.unwrap(), Event::Item(online));

    let mut messages = a.subscribe("orders.*").await.unwrap();
    let large = bytes(&"x".repeat(1 << 20));
    hub.publish("other.a", bytes("no")).await.unwrap();
    for payload in [bytes("\0one"), large.clone()] {
        hub.publish("orders.a", payload.clone()).await.unwrap();
        let expected = Delivery::Message {
            subject: "orders.a".into(),
            from: Principal::Hub,
            payload,
        };
        assert_eq!(messages.next().await.unwrap(), Event::Item(expected));
    }

    let _echo = a
        .serve_calls("echo", async |request| Ok(request.payload))
        .await
        .unwrap();
    assert_eq!(hub.call("echo", large.clone(), SOON).await.unwrap(), large);

    let report = hub.inspect().await.unwrap();
    assert_eq!(report.connections.len(), 2);
    assert_eq!(report.counters.missed, 0);
    bus.stop().await;
}

/// Clients that connect and never say who they are fill their own part of the server's room. Whoever has a certificate the directory knows still comes in.
#[tokio::test(flavor = "multi_thread")]
async fn silent_strangers_keep_nobody_known_out() {
    let fleet = Fleet::new();
    let limits = orbit_bus::Limits {
        connections: 5,
        unproven: 2,
        ..limits()
    };
    let bus = fleet.bus(limits);
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &[node("a"), user("7")])).await;
    // One stranger has no certificate, and one has one that the directory does not name.
    let other = fleet.leaf(&node("b"));
    let other = tls::Identity::from_pem(&other.certificate, &other.key).unwrap();
    let nobody = tls::client(&fleet.root, None).unwrap();
    let unknown = tls::client(&fleet.root, Some(&other)).unwrap();
    let endpoint = &all(&bus)[0];
    let silent = [
        dial(endpoint, &nobody, tuning()).await.unwrap(),
        dial(endpoint, &unknown, tuning()).await.unwrap(),
    ];
    let refusal = |ended| match ended {
        orbit_bus_client::Error::Refused(refusal) => refusal.code,
        other => panic!("{other}"),
    };
    for tls in [&unknown, &nobody] {
        let third = dial(endpoint, tls, tuning()).await.unwrap();
        let ended = tokio::time::timeout(SOON, third.closed()).await.unwrap();
        assert_eq!(refusal(ended), code::QUOTA);
    }
    let ticket = || Credentials::Ticket(fleet.ticket("7", 600));
    refused(&fleet.client(ticket(), all(&bus)), code::QUOTA).await;
    let known = [
        fleet.connect(&node("a"), all(&bus)).await,
        fleet.connect(&node("a"), all(&bus)).await,
    ];
    for link in &silent {
        let ended = tokio::time::timeout(Duration::from_millis(50), link.closed());
        assert!(
            ended.await.is_err(),
            "a stranger within the limit still has time"
        );
    }

    // Everybody together: two strangers, the Hub and the node twice.
    let sixth = fleet.start(&node("a"), all(&bus));
    refused(&sixth, code::QUOTA).await;
    drop((sixth, silent));
    connected(&fleet.client(ticket(), all(&bus))).await;
    drop(known);
}

/// TLS settings with a chain, as a node that forges one would make them. They check the other end in the ordinary way,
/// so an intermediate CA of the root is good enough for them.
fn chain_tls(
    fleet: &Fleet,
    leaf: &Leaf,
    chain: Vec<CertificateDer<'static>>,
) -> (Arc<ClientConfig>, Arc<ServerConfig>) {
    let key = || PrivatePkcs8KeyDer::from_pem_slice(leaf.key.as_bytes()).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(fleet.root_der.clone()).unwrap();
    let roots = Arc::new(roots);
    #[expect(deprecated, reason = "the ring provider, as everywhere else")]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut client = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(Arc::clone(&roots))
        .with_client_auth_cert(chain.clone(), key().into())
        .unwrap();
    let verifier = WebPkiClientVerifier::builder_with_provider(roots, Arc::clone(&provider))
        .allow_unauthenticated()
        .build()
        .unwrap();
    let mut server = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key().into())
        .unwrap();
    client.alpn_protocols = vec![ALPN.to_vec()];
    server.alpn_protocols = vec![ALPN.to_vec()];
    (Arc::new(client), Arc::new(server))
}

/// A client that proves itself through a node's intermediate CA gets no connection.
#[tokio::test(flavor = "multi_thread")]
async fn the_bus_refuses_a_client_certificate_an_intermediate_ca_signed() {
    let fleet = Fleet::new();
    let bus = fleet.bus(limits());
    let (leaf, intermediate) = fleet.forge(&Principal::Hub);
    let (tls, _) = chain_tls(&fleet, &leaf, vec![leaf.der(), intermediate]);

    // The client's half of the handshake ends first, so the refusal comes right after it.
    let link = dial(&all(&bus)[0], &tls, tuning()).await.unwrap();
    let reason = tokio::time::timeout(SOON, link.closed()).await.unwrap();
    // TLS alert 48: the bus knows no such CA.
    assert!(reason.to_string().ends_with("error 48"), "{reason}");

    // The forged leaf alone, without the chain that explains it.
    let forged = fleet.client(credentials(leaf), all(&bus));
    let mut status = forged.status();
    let tried = status.wait_for(|status| status.last_error.is_some());
    let tried = tokio::time::timeout(SOON, tried).await.unwrap().unwrap();
    assert_eq!(tried.connected, None);
    drop(tried);
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    let report = hub.inspect().await.unwrap();
    assert_eq!(report.connections.len(), 1);
    assert!(report.counters.refused_connections >= 2);
}

/// Serves TLS handshakes with `tls` and answers its address.
fn handshakes(tls: &Arc<ServerConfig>) -> Endpoint {
    let config = server(tls, Tuning::default()).unwrap();
    let quic = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let port = quic.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Some(incoming) = quic.accept().await {
            tokio::spawn(async move {
                if let Ok(connection) = incoming.await {
                    connection.closed().await;
                }
            });
        }
    });
    Endpoint {
        host: "127.0.0.1".into(),
        port,
    }
}

/// A client takes neither a server behind a node's intermediate CA nor a node that serves at the bus's address.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_refuses_a_server_that_is_no_bus_of_the_root() {
    let fleet = Fleet::new();
    let own = fleet.leaf(&node("a"));
    let identity = tls::Identity::from_pem(&own.certificate, &own.key).unwrap();
    let honest = tls::client(&fleet.root, Some(&identity)).unwrap();
    let bus = Principal::Bus("one".into());

    let (forged, intermediate) = fleet.forge(&bus);
    let chain = vec![forged.der(), intermediate];
    let (ordinary, own) = chain_tls(&fleet, &forged, chain);
    let endpoint = handshakes(&own);
    // The chain itself is good: an ordinary client of the same root takes it.
    dial(&endpoint, &ordinary, tuning()).await.unwrap();
    let error = dial(&endpoint, &honest, tuning()).await.unwrap_err();
    assert!(error.to_string().contains("UnknownIssuer"), "{error}");

    let other = fleet.leaf(&node("b"));
    let (_, own) = chain_tls(&fleet, &other, vec![other.der()]);
    assert!(dial(&handshakes(&own), &honest, tuning()).await.is_err());
    let good = fleet.leaf(&bus);
    let (_, own) = chain_tls(&fleet, &good, vec![good.der()]);
    let endpoint = handshakes(&own);
    dial(&endpoint, &honest, tuning()).await.unwrap();
    // The certificate does not hold this address.
    let mut elsewhere = endpoint;
    elsewhere.host = "127.0.0.2".into();
    let dialed = dial(&elsewhere, &honest, tuning());
    let dialed = tokio::time::timeout(Duration::from_secs(1), dialed).await;
    assert!(dialed.map_or(true, |dialed| dialed.is_err()));
}
