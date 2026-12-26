//! A node holds an intermediate CA of the Fleet Root CA for its sites. What it signs is a valid chain under the root, and
//! still proves no principal of the bulk lane.

mod support;

use std::sync::Arc;

use orbit_bulk::identity::Principal;
use orbit_bulk::net::{accept_secure, secure};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use support::{Fleet, node};
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// The TLS settings of a node that signed itself a certificate for `principal` with its own intermediate CA.
fn forged(fleet: &Fleet, principal: &Principal) -> (TlsConnector, TlsAcceptor) {
    let (chain, key) = fleet.forge(principal);
    let key = PrivatePkcs8KeyDer::from(key);
    let mut roots = RootCertStore::empty();
    roots.add(fleet.root_der.clone()).unwrap();
    let roots = Arc::new(roots);
    #[expect(
        deprecated,
        reason = "Use the same ring provider as the workspace TLS clients"
    )]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let client = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(Arc::clone(&roots))
        .with_client_auth_cert(chain.clone(), key.clone_key().into())
        .unwrap();
    let verifier = WebPkiClientVerifier::builder_with_provider(roots, Arc::clone(&provider))
        .build()
        .unwrap();
    let server = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key.into())
        .unwrap();
    (Arc::new(client).into(), Arc::new(server).into())
}

#[tokio::test]
async fn a_node_s_intermediate_ca_certifies_no_principal_on_either_side() {
    let fleet = Fleet::new();
    for principal in [Principal::Hub, Principal::Relay, node("b")] {
        let (connector, acceptor) = forged(&fleet, &principal);
        let name = || principal.dns_name().try_into().unwrap();

        // The chain itself is good: plain TLS under the same root takes it, in both directions.
        let (near, far) = tokio::io::duplex(1 << 16);
        let (client, server) = tokio::join!(connector.connect(name(), near), acceptor.accept(far));
        client.unwrap();
        let server = server.unwrap();
        let chain: &[CertificateDer<'_>] = server.get_ref().1.peer_certificates().unwrap();
        assert_eq!(chain.len(), 2);
        assert!(!principal.presented(Some(chain)));

        // As the server, to an honest client.
        let honest = fleet.identity(&node("a"));
        let (near, far) = tokio::io::duplex(1 << 16);
        let (client, _) = tokio::join!(secure(near, &principal, &honest), acceptor.accept(far));
        let error = client.map(drop).unwrap_err();
        assert!(error.to_string().contains("Fleet Root CA"), "{error}");

        // As the client, to an honest server.
        let (near, far) = tokio::io::duplex(1 << 16);
        let honest_name = node("a").dns_name().try_into().unwrap();
        let (_, server) = tokio::join!(
            connector.connect(honest_name, near),
            accept_secure(far, &honest)
        );
        let error = server.map(drop).unwrap_err();
        assert!(error.to_string().contains("Fleet Root CA"), "{error}");
    }
}
