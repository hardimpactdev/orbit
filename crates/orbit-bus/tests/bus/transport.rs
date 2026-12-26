use std::sync::Arc;
use std::time::{Duration, Instant};

use orbit_bus_client::Credentials;
use orbit_bus_client::client::{Delivery, Document, Event, Presence};
use orbit_bus_client::link::{Tuning, dial, quic_server};
use orbit_bus_client::tls::{self, PerTransport};
use orbit_bus_proto::stream::Generation;
use orbit_bus_proto::{ALPN, Endpoint, Principal, Transport, code};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, pem::PemObject as _};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::AsyncReadExt as _;
use tokio::net::{TcpListener, TcpStream, UdpSocket};

use crate::fleet::*;

/// Messages, calls, retained documents and presence, all over one transport.
#[tokio::test(flavor = "multi_thread")]
async fn both_transports_carry_everything() {
    for transport in BOTH {
        let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
        let bus = fleet.bus(dir.path(), limits()).await;
        let hub = fleet.connect(&Principal::Hub, over(&bus, transport)).await;
        sync(&hub, &fleet.directory(1, &[node("a")])).await;
        let mut presence = hub.watch_presence().await.unwrap();
        assert_eq!(presence.next().await.unwrap(), Event::Current);

        let a = fleet.connect(&node("a"), over(&bus, transport)).await;
        let status = connected(&a).await;
        assert_eq!(status.transport, transport);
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

        let generation = Generation::new(1, 1);
        a.put_retained("state.a", generation, bytes("up"))
            .await
            .unwrap();
        let document = Document::Value {
            key: "state.a".into(),
            generation,
            payload: bytes("up"),
        };
        assert_eq!(hub.get_retained("state.a").await.unwrap(), document);
        let report = hub.inspect().await.unwrap();
        assert_eq!(report.connections.len(), 2);
        assert!(report.connections.iter().all(|c| c.transport == transport));
        assert_eq!((report.documents, report.document_bytes), (1, 2));
        assert_eq!(report.counters.missed, 0);
        bus.stop().await;
    }
}

/// QUIC wins when it works. When nothing answers on UDP, WSS connects after QUIC's head start.
#[tokio::test(flavor = "multi_thread")]
async fn wss_takes_over_when_udp_is_blocked() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let bus = fleet.bus(dir.path(), limits()).await;
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    assert_eq!(connected(&hub).await.transport, Transport::Quic);

    // It takes every packet and answers none.
    let hole = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut endpoints = all(&bus);
    endpoints[0].port = hole.local_addr().unwrap().port();
    let began = Instant::now();
    let hub = fleet.connect(&Principal::Hub, endpoints).await;
    let took = began.elapsed();
    assert_eq!(connected(&hub).await.transport, Transport::Wss);
    assert!(took >= Duration::from_millis(250), "{took:?}");
    assert!(took < Duration::from_secs(2), "{took:?}");
}

/// Clients that connect and never say who they are fill their own part of the server's room, over both transports
/// together. Whoever has a certificate the directory knows still comes in.
#[tokio::test(flavor = "multi_thread")]
async fn silent_strangers_keep_nobody_known_out() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let limits = orbit_bus::Limits {
        connections: 5,
        unproven: 2,
        ..limits()
    };
    let bus = fleet.bus(dir.path(), limits).await;
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    sync(&hub, &fleet.directory(1, &[node("a"), user("7")])).await;
    // One stranger has no certificate, and one has one that the directory does not name.
    let other = fleet.leaf(&node("b"));
    let other = tls::Identity::from_pem(&other.certificate, &other.key).unwrap();
    let nobody = tls::client(&fleet.root, None).unwrap();
    let unknown = tls::client(&fleet.root, Some(&other)).unwrap();
    let quic = &over(&bus, Transport::Quic)[0];
    let wss = &over(&bus, Transport::Wss)[0];
    let silent = [
        dial(quic, &nobody, tuning()).await.unwrap(),
        dial(wss, &unknown, tuning()).await.unwrap(),
    ];
    let refusal = |ended| match ended {
        orbit_bus_client::Error::Refused(refusal) => refusal.code,
        other => panic!("{other}"),
    };
    for (endpoint, tls) in [(quic, &unknown), (wss, &nobody)] {
        let third = dial(endpoint, tls, tuning()).await.unwrap();
        let ended = tokio::time::timeout(SOON, third.closed()).await.unwrap();
        assert_eq!(refusal(ended), code::QUOTA);
    }
    let ticket = || Credentials::Ticket(fleet.ticket("7", 600));
    refused(
        &fleet.client(ticket(), over(&bus, Transport::Quic)),
        code::QUOTA,
    )
    .await;
    let known = [
        fleet.connect(&node("a"), over(&bus, Transport::Quic)).await,
        fleet.connect(&node("a"), over(&bus, Transport::Wss)).await,
    ];
    for link in &silent {
        let ended = tokio::time::timeout(Duration::from_millis(50), link.closed());
        assert!(
            ended.await.is_err(),
            "a stranger within the limit still has time"
        );
    }

    // Everybody together: two strangers, the Hub and the node twice.
    let sixth = fleet.start(&node("a"), over(&bus, Transport::Quic));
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
) -> (PerTransport<ClientConfig>, PerTransport<ServerConfig>) {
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
    let wss = (Arc::new(client.clone()), Arc::new(server.clone()));
    client.alpn_protocols = vec![ALPN.to_vec()];
    server.alpn_protocols = vec![ALPN.to_vec()];
    (
        PerTransport {
            quic: Arc::new(client),
            wss: wss.0,
        },
        PerTransport {
            quic: Arc::new(server),
            wss: wss.1,
        },
    )
}

/// A client that proves itself through a node's intermediate CA gets no connection.
#[tokio::test(flavor = "multi_thread")]
async fn the_bus_refuses_a_client_certificate_an_intermediate_ca_signed() {
    let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
    let bus = fleet.bus(dir.path(), limits()).await;
    let (leaf, intermediate) = fleet.forge(&Principal::Hub);
    let (tls, _) = chain_tls(&fleet, &leaf, vec![leaf.der(), intermediate]);

    // The client's half of the handshake ends first, so the refusal comes right after it.
    let link = dial(&over(&bus, Transport::Quic)[0], &tls, tuning())
        .await
        .unwrap();
    let reason = tokio::time::timeout(SOON, link.closed()).await.unwrap();
    assert!(reason.to_string().contains("nknown"), "{reason}");

    let tcp = TcpStream::connect(bus.wss).await.unwrap();
    let name = ServerName::try_from("127.0.0.1").unwrap();
    let mut io = tokio_rustls::TlsConnector::from(tls.wss)
        .connect(name, tcp)
        .await
        .unwrap();
    let error = io.read_u8().await.unwrap_err().to_string();
    assert!(
        error.contains("UnknownCA") || error.contains("alert"),
        "{error}"
    );

    // The forged leaf alone, without the chain that explains it.
    for transport in BOTH {
        let forged = fleet.client(credentials(leaf.clone()), over(&bus, transport));
        let mut status = forged.status();
        let tried = status.wait_for(|status| status.last_error.is_some());
        let status = tokio::time::timeout(SOON, tried).await.unwrap().unwrap();
        assert_eq!(status.connected, None);
    }
    let hub = fleet.connect(&Principal::Hub, all(&bus)).await;
    let report = hub.inspect().await.unwrap();
    assert_eq!(report.connections.len(), 1);
    assert!(report.counters.refused_connections >= 4);
}

/// Serves TLS handshakes with `tls` over both transports and answers its addresses.
async fn handshakes(tls: PerTransport<ServerConfig>) -> [Endpoint; 2] {
    let config = quic_server(&tls, Tuning::default()).unwrap();
    let quic = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ports = [
        (Transport::Quic, quic.local_addr().unwrap().port()),
        (Transport::Wss, tcp.local_addr().unwrap().port()),
    ];
    tokio::spawn(async move {
        while let Some(incoming) = quic.accept().await {
            tokio::spawn(async move {
                if let Ok(connection) = incoming.await {
                    connection.closed().await;
                }
            });
        }
    });
    tokio::spawn(async move {
        let acceptor = tokio_rustls::TlsAcceptor::from(tls.wss);
        while let Ok((stream, _)) = tcp.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(io) = acceptor.accept(stream).await
                    && let Ok(link) =
                        orbit_bus_client::link::Link::accept_wss(io, Tuning::default()).await
                {
                    link.closed().await;
                }
            });
        }
    });
    ports.map(|(transport, port)| Endpoint {
        transport,
        host: "127.0.0.1".into(),
        port,
    })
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
    let (ordinary, server) = chain_tls(&fleet, &forged, chain);
    let endpoints = handshakes(server).await;
    for endpoint in &endpoints {
        // The chain itself is good: an ordinary client of the same root takes it.
        dial(endpoint, &ordinary, tuning()).await.unwrap();
        let error = dial(endpoint, &honest, tuning()).await.unwrap_err();
        assert!(error.to_string().contains("UnknownIssuer"), "{error}");
    }

    let other = fleet.leaf(&node("b"));
    let (_, server) = chain_tls(&fleet, &other, vec![other.der()]);
    for endpoint in &handshakes(server).await {
        assert!(dial(endpoint, &honest, tuning()).await.is_err());
    }
    let good = fleet.leaf(&bus);
    let (_, server) = chain_tls(&fleet, &good, vec![good.der()]);
    for endpoint in &handshakes(server).await {
        dial(endpoint, &honest, tuning()).await.unwrap();
        // The certificate does not hold this address.
        let mut elsewhere = endpoint.clone();
        elsewhere.host = "127.0.0.2".into();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), dial(&elsewhere, &honest, tuning()))
                .await
                .map_or(true, |dialed| dialed.is_err())
        );
    }
}
