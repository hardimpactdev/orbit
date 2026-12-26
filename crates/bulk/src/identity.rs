//! Who is at the other end: a leaf certificate under the Fleet Root CA that names one [`Principal`]. Both ends present
//! one (mutual TLS 1.3) and each compares the other's with the principal its ticket names.
//!
//! Only the Fleet Root CA itself certifies a principal. Nodes hold intermediate CAs of the same root for their sites, so
//! a chain through any intermediate proves nothing here, whatever names it may sign ([`direct`]).
//!
//! A node makes its key in memory and the Hub certifies the public half over the node's own NATS subject, so no private
//! key crosses the wire or reaches a disk.

use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore, ServerConfig, server::WebPkiClientVerifier};
use rustls_pki_types::pem::PemObject as _;
use serde::{Deserialize, Serialize};
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// A certificate the other end presented.
pub type Certificate = CertificateDer<'static>;

/// One end of a transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Principal {
    Node(String),
    Hub,
    Relay,
}

impl std::fmt::Display for Principal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Node(name) => write!(f, "node {name}"),
            Self::Hub => f.write_str("the Hub"),
            Self::Relay => f.write_str("the relay"),
        }
    }
}

/// The leaf of `chain` when it is all the other end presented: the handshake then checked it against the root alone.
#[must_use]
pub fn direct<'a, 'c>(chain: Option<&'a [CertificateDer<'c>]>) -> Option<&'a CertificateDer<'c>> {
    match chain {
        Some([leaf]) => Some(leaf),
        _ => None,
    }
}

impl Principal {
    #[must_use]
    pub const fn is_node(&self) -> bool {
        matches!(self, Self::Node(_))
    }

    /// The DNS name in the principal's certificate. A node name may hold characters and lengths a DNS label may not, and
    /// DNS names compare without case, so a node's label is the hexadecimal of its name in chunks of one label each.
    /// `.invalid` never resolves (RFC 2606).
    #[must_use]
    pub fn dns_name(&self) -> String {
        match self {
            Self::Hub => "hub.bulk.orbit.invalid".into(),
            Self::Relay => "relay.bulk.orbit.invalid".into(),
            Self::Node(name) => {
                let hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
                let labels: Vec<&str> = hex
                    .as_bytes()
                    .chunks(62)
                    .map(|chunk| std::str::from_utf8(chunk).expect("hexadecimal is ASCII"))
                    .collect();
                format!("{}.node.bulk.orbit.invalid", labels.join("."))
            }
        }
    }

    pub(crate) fn server_name(&self) -> Result<ServerName<'static>, String> {
        ServerName::try_from(self.dns_name()).map_err(|_| format!("{self} has no TLS name"))
    }

    /// Whether the end that presented `chain` proved to be this principal. The handshake already checked the chain.
    #[must_use]
    pub fn presented(&self, chain: Option<&[CertificateDer<'_>]>) -> bool {
        let Some(leaf) = direct(chain) else {
            return false;
        };
        let Ok(name) = self.server_name() else {
            return false;
        };
        webpki::EndEntityCert::try_from(leaf)
            .is_ok_and(|leaf| leaf.verify_is_valid_for_subject_name(&name).is_ok())
    }
}

/// This end's TLS settings for both sides of a connection.
#[derive(Clone)]
pub struct Identity {
    client: Arc<ClientConfig>,
    server: Arc<ServerConfig>,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity").finish_non_exhaustive()
    }
}

impl Identity {
    /// The settings from a leaf certificate, its PKCS #8 key and the Fleet Root CA certificate, all PEM.
    ///
    /// # Errors
    /// A part is malformed, or the key does not belong to the certificate.
    pub fn from_pem(certificate: &str, key: &str, root: &str) -> Result<Self, String> {
        let key = PrivatePkcs8KeyDer::from_pem_slice(key.as_bytes())
            .map_err(|e| format!("bulk identity key: {e}"))?;
        Self::new(certificate, key.into(), root)
    }

    /// [`Self::from_pem`] with the key as PKCS #8 DER, which a node holds only in memory.
    ///
    /// # Errors
    /// As [`Self::from_pem`].
    pub fn from_der_key(certificate: &str, key: &[u8], root: &str) -> Result<Self, String> {
        Self::new(
            certificate,
            PrivatePkcs8KeyDer::from(key.to_vec()).into(),
            root,
        )
    }

    fn new(certificate: &str, key: PrivateKeyDer<'static>, root: &str) -> Result<Self, String> {
        let bad = |what: &str, e: &dyn std::fmt::Display| format!("bulk identity {what}: {e}");
        let leaf = CertificateDer::from_pem_slice(certificate.as_bytes())
            .map_err(|e| bad("certificate", &e))?;
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(root.as_bytes()).map_err(|e| bad("root", &e))?)
            .map_err(|e| bad("root", &e))?;
        let roots = Arc::new(roots);
        #[expect(
            deprecated,
            reason = "Use the same ring provider as the workspace TLS clients"
        )]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls13 = &[&rustls::version::TLS13];
        let mut client = ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_protocol_versions(tls13)
            .map_err(|e| bad("TLS", &e))?
            .with_root_certificates(Arc::clone(&roots))
            .with_client_auth_cert(vec![leaf.clone()], key.clone_key())
            .map_err(|e| bad("key", &e))?;
        // Every connection proves both certificates again.
        client.resumption = rustls::client::Resumption::disabled();
        let verifier = WebPkiClientVerifier::builder_with_provider(roots, Arc::clone(&provider))
            .build()
            .map_err(|e| bad("root", &e))?;
        let server = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(tls13)
            .map_err(|e| bad("TLS", &e))?
            .with_client_cert_verifier(verifier)
            .with_single_cert(vec![leaf], key)
            .map_err(|e| bad("key", &e))?;
        Ok(Self {
            client: Arc::new(client),
            server: Arc::new(server),
        })
    }

    #[must_use]
    pub fn connector(&self) -> TlsConnector {
        TlsConnector::from(Arc::clone(&self.client))
    }

    #[must_use]
    pub fn acceptor(&self) -> TlsAcceptor {
        TlsAcceptor::from(Arc::clone(&self.server))
    }
}

/// A key a node made for itself and asks the Hub to certify.
#[cfg(feature = "transfer")]
pub struct NodeKey(rcgen::KeyPair);

#[cfg(feature = "transfer")]
impl NodeKey {
    /// A fresh P-256 key.
    ///
    /// # Errors
    /// The OS has no randomness.
    pub fn generate() -> Result<Self, String> {
        rcgen::KeyPair::generate()
            .map(Self)
            .map_err(|e| format!("make a bulk identity key: {e}"))
    }

    /// The public half, a PEM `PUBLIC KEY`.
    #[must_use]
    pub fn public_pem(&self) -> String {
        self.0.public_key_pem()
    }

    /// The identity once the Hub certified the key.
    ///
    /// # Errors
    /// As [`Identity::from_pem`].
    pub fn certified(&self, certificate: &str, root: &str) -> Result<Identity, String> {
        Identity::from_der_key(certificate, self.0.serialized_der(), root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_principal_has_its_own_valid_tls_name() {
        let long = "n".repeat(63);
        let names: std::collections::BTreeSet<String> = [
            Principal::Hub,
            Principal::Relay,
            Principal::Node("hub".into()),
            Principal::Node("Web_1".into()),
            Principal::Node("web_1".into()),
            Principal::Node(long),
        ]
        .iter()
        .map(|p| {
            p.server_name().unwrap();
            p.dns_name()
        })
        .collect();
        assert_eq!(names.len(), 6);
    }

    #[test]
    fn no_certificate_proves_nothing() {
        assert!(!Principal::Hub.presented(None));
        assert!(!Principal::Hub.presented(Some(&[])));
    }
}
