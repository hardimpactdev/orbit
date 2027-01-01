use std::sync::Arc;
use std::time::Duration;

use orbit_proto::cluster::{Access, DIRECT_ACCESS_DENIED, DIRECT_ACCESS_HEADER, Probe};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use super::*;

const DOMAIN: &str = "shop.orbit";

/// A Fleet Root stand-in and a leaf for `DOMAIN` it signs.
struct Pki {
    root: String,
    leaf: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

fn pki() -> Pki {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let root_key = KeyPair::generate().unwrap();
    let root = params.self_signed(&root_key).unwrap().pem();
    let issuer = Issuer::new(params, root_key);
    let key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec![DOMAIN.into()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    Pki {
        root,
        leaf: leaf.der().clone(),
        key: PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
    }
}

/// How the stand-in site decides a request, as Caddy would or as a broken policy would.
#[derive(Clone, Copy)]
enum Policy {
    /// Answers 200: the client is admitted.
    Admit,
    /// Answers the marked 403 to every client: an empty, fail-closed policy.
    Refuse,
    /// Admits only loopback, but reads it from `X-Forwarded-For`: the spoofable policy Orbit must never render.
    TrustsForwardedFor,
    /// The application's own 403, without the policy's marker.
    ApplicationForbidden,
}

async fn site(pki: &Pki, policy: Policy) -> String {
    #[expect(
        deprecated,
        reason = "Use the same ring provider as the agent's database clients"
    )]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
                assert!(head.contains(&format!("host: {DOMAIN}")), "{head}");
                let denied = format!(
                    "HTTP/1.1 403 Forbidden\r\n{DIRECT_ACCESS_HEADER}: {DIRECT_ACCESS_DENIED}\r\nContent-Length: 0\r\n\r\n"
                );
                let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_owned();
                let answer = match policy {
                    Policy::Admit => ok,
                    Policy::Refuse => denied,
                    Policy::TrustsForwardedFor if head.contains("x-forwarded-for: 127.0.0.1") => ok,
                    Policy::TrustsForwardedFor => denied,
                    Policy::ApplicationForbidden => {
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_owned()
                    }
                };
                let _ = tls.write_all(answer.as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    address
}

fn probe(address: &str, access: Option<Access>) -> Probe {
    Probe {
        domain: DOMAIN.into(),
        address: address.into(),
        allowed_sources: Vec::new(),
        access,
        trust: Trust::Fleet,
        leaf_sha256: None,
    }
}

/// The clients of a node whose Fleet Root CA is `fleet`, in a world whose one public authority is `public`.
fn clients(fleet: &Pki, public: &Pki) -> Clients {
    let root = CertificateDer::from_pem_slice(public.root.as_bytes()).unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(root).unwrap();
    Clients::new(&fleet.root, &roots.roots).unwrap()
}

async fn run(
    pki: &Pki,
    policy: Policy,
    access: Option<Access>,
) -> Result<ProbeReport, ActionError> {
    let address = site(pki, policy).await;
    let clients = Clients::new(&pki.root, &[]).unwrap();
    all(
        vec![probe(&address, access)],
        &clients,
        Duration::from_secs(2),
    )
    .await
}

#[tokio::test]
async fn an_allowed_direct_client_passes_and_reports_the_capability() {
    let pki = pki();
    let report = run(&pki, Policy::Admit, Some(Access::Allowed))
        .await
        .unwrap();
    assert_eq!(report.probed, 1);
    assert!(report.direct_client_policy);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["direct_client_policy"], true);
    assert_eq!(json["probed"], 1);
}

#[tokio::test]
async fn a_denied_direct_client_passes_only_when_the_policy_refuses() {
    let pki = pki();
    run(&pki, Policy::Refuse, Some(Access::Denied))
        .await
        .unwrap();
    let error = run(&pki, Policy::Admit, Some(Access::Denied))
        .await
        .unwrap_err();
    assert!(
        error.code() == "route.probe_failed"
            && error
                .message()
                .starts_with("route.probe_failed: shop.orbit at"),
        "{error}"
    );
    assert!(
        error
            .message()
            .contains("gave allowed where denied was expected"),
        "{error}"
    );
    let error = run(&pki, Policy::Refuse, Some(Access::Allowed))
        .await
        .unwrap_err();
    assert!(
        error
            .message()
            .contains("gave denied where allowed was expected"),
        "{error}"
    );
}

#[tokio::test]
async fn an_empty_policy_must_refuse_even_a_forwarded_loopback_claim() {
    let pki = pki();
    // An empty direct-client policy fails closed: the probe expects and finds a refusal.
    run(&pki, Policy::Refuse, Some(Access::Denied))
        .await
        .unwrap();
    // A policy that trusts the probe's spoofed X-Forwarded-For admits it, and the probe refuses that site.
    let error = run(&pki, Policy::TrustsForwardedFor, Some(Access::Denied))
        .await
        .unwrap_err();
    assert!(
        error
            .message()
            .contains("gave allowed where denied was expected"),
        "{error}"
    );
}

#[tokio::test]
async fn only_the_policys_marked_refusal_counts_as_denied() {
    let pki = pki();
    let error = run(&pki, Policy::ApplicationForbidden, Some(Access::Denied))
        .await
        .unwrap_err();
    assert!(
        error
            .message()
            .contains("gave allowed where denied was expected"),
        "{error}"
    );
    run(&pki, Policy::ApplicationForbidden, Some(Access::Allowed))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_certificate_from_another_root_fails_the_probe() {
    let served = pki();
    let other = pki();
    let address = site(&served, Policy::Admit).await;
    let clients = Clients::new(&other.root, &[]).unwrap();
    for access in [None, Some(Access::Allowed), Some(Access::Denied)] {
        let error = all(
            vec![probe(&address, access)],
            &clients,
            Duration::from_millis(600),
        )
        .await
        .unwrap_err();
        assert!(
            error.code() == "route.probe_failed"
                && error
                    .message()
                    .starts_with("route.probe_failed: shop.orbit at"),
            "{error}"
        );
        assert!(
            error.message().to_ascii_lowercase().contains("certificate"),
            "{error}"
        );
    }
    assert!(Clients::new("not a certificate", &[]).is_err());
}

/// A node's own authority signs private names too, so only the public authorities may prove a public certificate.
#[tokio::test]
async fn a_public_certificate_is_proved_without_the_fleet_root_and_by_its_leaf() {
    let (fleet, public) = (pki(), pki());
    let clients = clients(&fleet, &public);
    let check = async |served: &Pki, trust: Trust, leaf: Option<&Pki>| {
        let address = site(served, Policy::Admit).await;
        let probe = Probe {
            trust,
            leaf_sha256: leaf.map(|pki| orbit_proto::pki::sha256_hex(&pki.leaf)),
            ..probe(&address, None)
        };
        all(vec![probe], &clients, Duration::from_millis(600)).await
    };
    let report = check(&public, Trust::Public, Some(&public)).await.unwrap();
    assert!(report.public_certificates);
    check(&fleet, Trust::Fleet, None).await.unwrap();
    for (served, trust) in [(&fleet, Trust::Public), (&public, Trust::Fleet)] {
        let error = check(served, trust, None).await.unwrap_err();
        assert_eq!(error.code(), "route.probe_failed", "{error}");
    }
    // The certificate before a renewal is as trusted, and does not prove the new one.
    let error = check(&public, Trust::Public, Some(&fleet))
        .await
        .unwrap_err();
    assert!(error.message().contains("another certificate"), "{error}");
}

#[tokio::test]
async fn a_probe_without_an_access_decision_checks_tls_only() {
    let pki = pki();
    let report = run(&pki, Policy::Refuse, None).await.unwrap();
    assert!(report.direct_client_policy);
}

#[test]
fn the_decision_reads_the_status_and_the_policy_marker() {
    let denied = format!("HTTP/1.1 403 Forbidden\r\n{DIRECT_ACCESS_HEADER}: Denied\r\n\r\n");
    assert_eq!(decide(denied.as_bytes()).unwrap(), Access::Denied);
    let marked_ok = format!("HTTP/1.1 200 OK\r\n{DIRECT_ACCESS_HEADER}: denied\r\n\r\n");
    assert_eq!(decide(marked_ok.as_bytes()).unwrap(), Access::Allowed);
    assert_eq!(
        decide(b"HTTP/1.1 421 Misdirected Request\r\n\r\n").unwrap(),
        Access::Denied
    );
    assert!(decide(b"").is_err());
    assert!(decide(b"SSH-2.0-OpenSSH\r\n\r\n").is_err());
}

/// A member that never served anything has no CA yet: the Hub asks it what it can before it prepares it as a Router. What it says
/// of a site needs one all the same.
#[test]
fn an_agent_without_a_ca_says_what_it_can_and_proves_nothing() {
    let ctx = crate::executor::tests::ctx();
    assert!(ctx.roles.effective().pki.is_none());
    let ask = |probes: Vec<Probe>| {
        super::super::probe_cluster(&ctx, &serde_json::json!({ "probes": probes }))
    };
    let report: ProbeReport = serde_json::from_value(ask(Vec::new()).unwrap()).unwrap();
    assert_eq!(report.probed, 0);
    assert!(report.direct_client_policy && report.public_certificates);
    for trust in [Trust::Fleet, Trust::Public] {
        let site = Probe {
            trust,
            ..probe("127.0.0.1:1", None)
        };
        assert_eq!(ask(vec![site]).unwrap_err().code(), "pki.no_caddy");
    }
}
