//! Which Hub a verified Gateway connection reached.
//!
//! Every Orbit Gateway holds its own Fleet Root CA (`gateway-core` `pki`). It generates one when it
//! first needs it, or an operator imports one. The Gateway's TLS certificate chains up to that root:
//! a node intermediate it issued, or a leaf it issued directly. Orbit sets the Authority Key
//! Identifier on both. So the key identifier at the top of the chain a Gateway presents names its
//! Fleet Root CA. It stays the same across leaf and intermediate renewals and changes when the Hub
//! is replaced by one with another root.
//!
//! [`RecordingVerifier`] wraps the platform verifier and records that identifier only after the
//! platform verifier accepted the chain. A chain that fails verification records nothing, so a
//! Hub identity always comes from a connection the OS trusted.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};

use crate::gateway::{DEFAULT_ORBIT_HUB_URL, LEGACY_ORBIT_HUB_URL};

/// The Fleet Root CA's key identifier for a presented chain (`end_entity` first, then the
/// intermediates in the order the server sent them), as lowercase hex.
///
/// It is the Authority Key Identifier of the top-most certificate that is not self-signed: the key
/// that signed it is the root's. A self-signed root a server also sends is skipped. `None` when that
/// certificate carries no key identifier or does not parse: nothing then names the Hub.
#[must_use]
pub fn fleet_ca_key_id(end_entity: &[u8], intermediates: &[&[u8]]) -> Option<String> {
    let top = std::iter::once(end_entity)
        .chain(intermediates.iter().copied())
        .filter_map(Certificate::parse)
        .rfind(|cert| !cert.self_signed())?;
    let key_id = top.authority_key_id?;
    (!key_id.is_empty()).then(|| key_id.iter().map(|b| format!("{b:02x}")).collect())
}

/// `scope` (a Hub's origin and what tells it apart, such as `#fleet-ca=<key>`) with the Hub's older name replaced by
/// its current one. Both names reach the same Hub, so they are one scope; any other origin is left as it is.
#[must_use]
pub fn current_scope(scope: &str) -> String {
    renamed(scope, LEGACY_ORBIT_HUB_URL, DEFAULT_ORBIT_HUB_URL).unwrap_or_else(|| scope.to_owned())
}

/// The scope a client from before the Hub's name changed recorded for `scope`, if it had another.
#[must_use]
pub(crate) fn legacy_scope(scope: &str) -> Option<String> {
    renamed(scope, DEFAULT_ORBIT_HUB_URL, LEGACY_ORBIT_HUB_URL)
}

fn renamed(scope: &str, from: &str, to: &str) -> Option<String> {
    let rest = scope.strip_prefix(from)?;
    (rest.is_empty() || rest.starts_with(['/', '#'])).then(|| format!("{to}{rest}"))
}

/// The fields of one DER certificate this module reads.
struct Certificate<'a> {
    issuer: &'a [u8],
    subject: &'a [u8],
    authority_key_id: Option<&'a [u8]>,
}

impl<'a> Certificate<'a> {
    fn parse(der: &'a [u8]) -> Option<Self> {
        let (cert, _) = Der::expect(der, SEQUENCE)?;
        let (tbs, _) = Der::expect(cert, SEQUENCE)?;
        let mut rest = tbs;
        // version [0] EXPLICIT, optional.
        if rest.first() == Some(&CONTEXT_0) {
            rest = Der::read(rest)?.rest;
        }
        let serial = Der::read(rest)?;
        let signature = Der::read(serial.rest)?;
        let issuer = Der::read(signature.rest)?;
        let validity = Der::read(issuer.rest)?;
        let subject = Der::read(validity.rest)?;
        let spki = Der::read(subject.rest)?;
        let mut rest = spki.rest;
        let mut authority_key_id = None;
        while !rest.is_empty() {
            let field = Der::read(rest)?;
            rest = field.rest;
            if field.tag == CONTEXT_3 {
                authority_key_id = find_authority_key_id(field.content)?;
            }
        }
        Some(Self {
            issuer: issuer.whole,
            subject: subject.whole,
            authority_key_id,
        })
    }

    fn self_signed(&self) -> bool {
        self.issuer == self.subject
    }
}

const SEQUENCE: u8 = 0x30;
const OID: u8 = 0x06;
const BOOLEAN: u8 = 0x01;
const OCTET_STRING: u8 = 0x04;
const CONTEXT_0: u8 = 0xa0;
const CONTEXT_3: u8 = 0xa3;
/// `keyIdentifier [0] IMPLICIT OCTET STRING`.
const KEY_IDENTIFIER: u8 = 0x80;
/// `id-ce-authorityKeyIdentifier`, 2.5.29.35.
const AUTHORITY_KEY_IDENTIFIER: &[u8] = &[0x55, 0x1d, 0x23];

/// `extensions [3] EXPLICIT SEQUENCE OF Extension`: the AKI's key identifier, `Ok(None)` without
/// one. `None` when the extensions do not parse.
fn find_authority_key_id(explicit: &[u8]) -> Option<Option<&[u8]>> {
    let (mut extensions, _) = Der::expect(explicit, SEQUENCE)?;
    while !extensions.is_empty() {
        let extension = Der::read(extensions)?;
        extensions = extension.rest;
        let (oid, after_oid) = Der::expect(extension.content, OID)?;
        if oid != AUTHORITY_KEY_IDENTIFIER {
            continue;
        }
        let mut value = after_oid;
        if value.first() == Some(&BOOLEAN) {
            value = Der::read(value)?.rest;
        }
        let (octets, _) = Der::expect(value, OCTET_STRING)?;
        let (aki, _) = Der::expect(octets, SEQUENCE)?;
        if aki.first() != Some(&KEY_IDENTIFIER) {
            return Some(None);
        }
        return Some(Some(Der::read(aki)?.content));
    }
    Some(None)
}

/// One DER TLV.
struct Der<'a> {
    tag: u8,
    /// Tag, length and content.
    whole: &'a [u8],
    content: &'a [u8],
    rest: &'a [u8],
}

impl<'a> Der<'a> {
    fn read(input: &'a [u8]) -> Option<Self> {
        let (&tag, after_tag) = input.split_first()?;
        // Certificates use single-byte tags only.
        if tag & 0x1f == 0x1f {
            return None;
        }
        let (&first, mut after_len) = after_tag.split_first()?;
        let len = if first < 0x80 {
            usize::from(first)
        } else {
            let count = usize::from(first & 0x7f);
            if count == 0 || count > 4 || after_len.len() < count {
                return None;
            }
            let (bytes, rest) = after_len.split_at(count);
            after_len = rest;
            bytes.iter().fold(0usize, |n, &b| (n << 8) | usize::from(b))
        };
        if after_len.len() < len {
            return None;
        }
        let (content, rest) = after_len.split_at(len);
        let header = input.len() - after_len.len();
        Some(Self {
            tag,
            whole: &input[..header + len],
            content,
            rest,
        })
    }

    fn expect(input: &'a [u8], tag: u8) -> Option<(&'a [u8], &'a [u8])> {
        let der = Self::read(input)?;
        (der.tag == tag).then_some((der.content, der.rest))
    }
}

/// The last Hub identity a [`RecordingVerifier`] saw verified.
#[derive(Clone, Default)]
pub struct HubIdentityCell(Arc<Mutex<Option<String>>>);

impl HubIdentityCell {
    /// The Fleet CA key identifier of the last chain verified, if it named one.
    #[must_use]
    pub fn get(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set(&self, value: Option<String>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = value;
    }
}

impl fmt::Debug for HubIdentityCell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HubIdentityCell").field(&self.get()).finish()
    }
}

/// A [`ServerCertVerifier`] that delegates every decision to `inner` and, once `inner` accepted a
/// chain, records its Fleet CA key identifier ([`fleet_ca_key_id`]) in a [`HubIdentityCell`].
pub struct RecordingVerifier {
    inner: Arc<dyn ServerCertVerifier>,
    seen: HubIdentityCell,
}

impl RecordingVerifier {
    #[must_use]
    pub fn new(inner: Arc<dyn ServerCertVerifier>, seen: HubIdentityCell) -> Self {
        Self { inner, seen }
    }
}

impl fmt::Debug for RecordingVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordingVerifier")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl ServerCertVerifier for RecordingVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let verified = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        let chain: Vec<&[u8]> = intermediates.iter().map(AsRef::as_ref).collect();
        self.seen.set(fleet_ca_key_id(end_entity.as_ref(), &chain));
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.inner.requires_raw_public_keys()
    }

    fn root_hint_subjects(&self) -> Option<&[DistinguishedName]> {
        self.inner.root_hint_subjects()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Chains shaped like Orbit's PKI, made with openssl: two Fleet Roots (A, B), node
    // intermediates under them (A1 and A2 are A's renewals) and leaves under those, plus a leaf
    // A issued directly. Certificates only; no keys.
    const ROOT_A: &[u8] = include_bytes!("../fixtures/hub-identity/rootA.der");
    const INT_A1: &[u8] = include_bytes!("../fixtures/hub-identity/intA1.der");
    const INT_A2: &[u8] = include_bytes!("../fixtures/hub-identity/intA2.der");
    const LEAF_A1: &[u8] = include_bytes!("../fixtures/hub-identity/leafA1.der");
    const LEAF_A2: &[u8] = include_bytes!("../fixtures/hub-identity/leafA2.der");
    const INT_B: &[u8] = include_bytes!("../fixtures/hub-identity/intB.der");
    const LEAF_B: &[u8] = include_bytes!("../fixtures/hub-identity/leafB.der");
    const LEAF_DIRECT: &[u8] = include_bytes!("../fixtures/hub-identity/leafDirect.der");

    /// `openssl x509 -noout -ext subjectKeyIdentifier` of the two roots.
    const ROOT_A_KEY_ID: &str = "e6a13fbd561e4d28f3137b85f91d944ac138f8e5";
    const ROOT_B_KEY_ID: &str = "8f1a7f7c084d2cf5b415f6b4816f87d50294151a";

    #[test]
    fn both_names_of_the_hub_are_one_scope() {
        assert_eq!(
            current_scope("https://gateway.orbit#fleet-ca=ab"),
            "https://hub.orbit#fleet-ca=ab"
        );
        for kept in [
            "https://hub.orbit#fleet-ca=ab",
            "https://gateway.orbit:8443#fleet-ca=ab",
            "https://gateway.orbit.example#fleet-ca=ab",
            "http://gateway.orbit#fleet-ca=ab",
            "https://10.44.0.1#fleet-ca=ab",
        ] {
            assert_eq!(current_scope(kept), kept);
        }
        assert_eq!(
            legacy_scope("https://hub.orbit#fleet-ca=ab").as_deref(),
            Some("https://gateway.orbit#fleet-ca=ab")
        );
        assert_eq!(legacy_scope("https://hub.example#fleet-ca=ab"), None);
    }

    #[test]
    fn a_chain_names_its_fleet_root_across_renewals_and_shapes() {
        assert_eq!(
            fleet_ca_key_id(LEAF_A1, &[INT_A1]).as_deref(),
            Some(ROOT_A_KEY_ID)
        );
        assert_eq!(
            fleet_ca_key_id(LEAF_A2, &[INT_A2]).as_deref(),
            Some(ROOT_A_KEY_ID),
            "a renewed intermediate and leaf are the same Hub"
        );
        assert_eq!(
            fleet_ca_key_id(LEAF_A1, &[INT_A1, ROOT_A]).as_deref(),
            Some(ROOT_A_KEY_ID),
            "a root the server also sends is skipped"
        );
        assert_eq!(
            fleet_ca_key_id(LEAF_DIRECT, &[]).as_deref(),
            Some(ROOT_A_KEY_ID),
            "a leaf the root issued directly"
        );
        assert_eq!(
            fleet_ca_key_id(LEAF_B, &[INT_B]).as_deref(),
            Some(ROOT_B_KEY_ID),
            "a replaced Hub with another root is another identity"
        );
    }

    #[test]
    fn a_chain_without_a_key_identifier_names_no_hub() {
        // A self-signed root alone: nothing above it to name.
        assert_eq!(fleet_ca_key_id(ROOT_A, &[]), None);
        assert_eq!(fleet_ca_key_id(b"not a certificate", &[]), None);
        assert_eq!(fleet_ca_key_id(&LEAF_A1[..LEAF_A1.len() / 2], &[]), None);
    }

    #[derive(Debug)]
    struct Fixed(bool);

    impl ServerCertVerifier for Fixed {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            if self.0 {
                Ok(ServerCertVerified::assertion())
            } else {
                Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::UnknownIssuer,
                ))
            }
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            Vec::new()
        }
    }

    fn verify(verifier: &RecordingVerifier, leaf: &[u8], chain: &[&[u8]]) -> bool {
        let leaf = CertificateDer::from(leaf.to_vec());
        let chain: Vec<CertificateDer<'_>> = chain
            .iter()
            .map(|c| CertificateDer::from(c.to_vec()))
            .collect();
        let name = ServerName::try_from("hub.orbit").expect("name");
        verifier
            .verify_server_cert(&leaf, &chain, &name, &[], UnixTime::now())
            .is_ok()
    }

    #[test]
    fn only_a_chain_the_platform_verified_is_recorded() {
        let seen = HubIdentityCell::default();
        let refusing = RecordingVerifier::new(Arc::new(Fixed(false)), seen.clone());
        assert!(!verify(&refusing, LEAF_A1, &[INT_A1]));
        assert_eq!(seen.get(), None, "a refused chain records nothing");

        let trusting = RecordingVerifier::new(Arc::new(Fixed(true)), seen.clone());
        assert!(verify(&trusting, LEAF_A1, &[INT_A1]));
        assert_eq!(seen.get().as_deref(), Some(ROOT_A_KEY_ID));
        assert!(verify(&trusting, LEAF_B, &[INT_B]));
        assert_eq!(
            seen.get().as_deref(),
            Some(ROOT_B_KEY_ID),
            "the latest verified wins"
        );
        assert!(!verify(&refusing, LEAF_A1, &[INT_A1]));
        assert_eq!(
            seen.get().as_deref(),
            Some(ROOT_B_KEY_ID),
            "a later refused chain changes nothing"
        );
    }
}
