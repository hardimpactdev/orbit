//! TLS 1.3 for both ends. The Fleet Root CA is the only trust anchor, and only what it signed itself counts: nodes hold
//! intermediate CAs of the same root for their sites, and a chain through one of them proves nothing here.
//!
//! A server proves its address and that it is a bus. A client that presents a certificate proves its principal; one
//! that presents none has a ticket.

use std::sync::Arc;

use orbit_bus_proto::{ALPN, Principal};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime, pem::PemObject as _,
};
use rustls::server::WebPkiClientVerifier;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, RootCertStore,
    SignatureScheme,
};

/// A certificate the Fleet Root CA signed, with its key.
pub struct Identity {
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity").finish_non_exhaustive()
    }
}

impl Identity {
    /// Reads a PEM certificate and its PEM PKCS #8 key.
    ///
    /// # Errors
    /// A part is malformed.
    pub fn from_pem(certificate: &str, key: &str) -> Result<Self, String> {
        let key = PrivatePkcs8KeyDer::from_pem_slice(key.as_bytes())
            .map_err(|e| format!("bus identity key: {e}"))?;
        Ok(Self {
            certificate: one_certificate(certificate)?,
            key: key.into(),
        })
    }

    /// The principal its certificate names.
    #[must_use]
    pub fn principal(&self) -> Option<Principal> {
        principal_of(&self.certificate)
    }
}

/// The only certificate in `pem`.
fn one_certificate(pem: &str) -> Result<CertificateDer<'static>, String> {
    let all: Vec<_> = CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| format!("bus certificate: {e}"))?;
    <[_; 1]>::try_from(all)
        .map(|[one]| one)
        .map_err(|all| format!("expected one bus certificate, found {}", all.len()))
}

/// The one principal `certificate` names. The caller has checked who signed it.
#[must_use]
pub fn principal_of(certificate: &CertificateDer<'_>) -> Option<Principal> {
    let certificate = webpki::EndEntityCert::try_from(certificate).ok()?;
    let mut names = certificate
        .valid_dns_names()
        .filter_map(Principal::from_certificate_name);
    names.next().filter(|_| names.next().is_none())
}

#[allow(
    deprecated,
    reason = "the ring provider of every workspace that builds this crate; not all of them resolve a rustls that deprecates it"
)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn roots(root: &str) -> Result<Arc<RootCertStore>, String> {
    let mut roots = RootCertStore::empty();
    roots
        .add(one_certificate(root)?)
        .map_err(|e| format!("the Fleet Root CA certificate: {e}"))?;
    Ok(Arc::new(roots))
}

/// Refuses a chain: the root must have signed the end's own certificate.
fn direct(intermediates: &[CertificateDer<'_>]) -> Result<(), Error> {
    if intermediates.is_empty() {
        Ok(())
    } else {
        Err(CertificateError::UnknownIssuer.into())
    }
}

/// Checks a bus server.
#[derive(Debug)]
struct DirectServer(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for DirectServer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        direct(intermediates)?;
        let verified =
            self.0
                .verify_server_cert(end_entity, &[], server_name, ocsp_response, now)?;
        match principal_of(end_entity) {
            Some(Principal::Bus(_)) => Ok(verified),
            _ => Err(CertificateError::ApplicationVerificationFailure.into()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0
            .verify_tls12_signature(message, certificate, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0
            .verify_tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// Checks a client that presents a certificate.
#[derive(Debug)]
struct DirectClient(Arc<dyn ClientCertVerifier>);

impl ClientCertVerifier for DirectClient {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.0.root_hint_subjects()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.0.client_auth_mandatory()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        direct(intermediates)?;
        self.0.verify_client_cert(end_entity, &[], now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0
            .verify_tls12_signature(message, certificate, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.0
            .verify_tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// One TLS configuration per transport: they differ in the application protocol.
#[derive(Debug, Clone)]
pub struct PerTransport<C> {
    /// For QUIC.
    pub quic: Arc<C>,
    /// For WSS.
    pub wss: Arc<C>,
}

/// A client's TLS: it trusts `root` alone and presents `identity` when it has one.
///
/// # Errors
/// A certificate is malformed, or the key is not the certificate's.
pub fn client(
    root: &str,
    identity: Option<&Identity>,
) -> Result<PerTransport<rustls::ClientConfig>, String> {
    let bad = |e: &dyn std::fmt::Display| format!("bus client TLS: {e}");
    let verifier = WebPkiServerVerifier::builder_with_provider(roots(root)?, provider())
        .build()
        .map_err(|e| bad(&e))?;
    let builder = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| bad(&e))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(DirectServer(verifier)));
    let mut config = match identity {
        Some(own) => builder
            .with_client_auth_cert(vec![own.certificate.clone()], own.key.clone_key())
            .map_err(|e| bad(&e))?,
        None => builder.with_no_client_auth(),
    };
    // Every connection proves both ends again.
    config.resumption = rustls::client::Resumption::disabled();
    let mut quic = config.clone();
    quic.alpn_protocols = vec![ALPN.to_vec()];
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(PerTransport {
        quic: Arc::new(quic),
        wss: Arc::new(config),
    })
}

/// A bus server's TLS: it trusts `root` alone, presents `identity`, and asks for a client certificate.
///
/// # Errors
/// As [`client`].
pub fn server(
    root: &str,
    identity: &Identity,
) -> Result<PerTransport<rustls::ServerConfig>, String> {
    let bad = |e: &dyn std::fmt::Display| format!("bus server TLS: {e}");
    let verifier = WebPkiClientVerifier::builder_with_provider(roots(root)?, provider())
        .allow_unauthenticated()
        .build()
        .map_err(|e| bad(&e))?;
    let mut config = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| bad(&e))?
        .with_client_cert_verifier(Arc::new(DirectClient(verifier)))
        .with_single_cert(vec![identity.certificate.clone()], identity.key.clone_key())
        .map_err(|e| bad(&e))?;
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    let mut quic = config.clone();
    quic.alpn_protocols = vec![ALPN.to_vec()];
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(PerTransport {
        quic: Arc::new(quic),
        wss: Arc::new(config),
    })
}
