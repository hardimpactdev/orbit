//! A node's own Ed25519 key. The Hub makes it when it enrolls the node and keeps only the public half. The node signs with
//! it what it asks the Hub over HTTP: a certificate for the message bus, and the proof of its forwarder.
//!
//! The WireGuard address alone proves no node: what runs in an Instance can leave through its host's address.
//!
//! Both halves are text: base32 of a type, the 32 bytes and a checksum. A seed starts with `SU` and a public key with `U`.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use data_encoding::BASE32_NOPAD;
use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// The type byte of a public key: `U`.
const PUBLIC: u8 = 20 << 3;
/// The type bytes of a seed for such a key: `SU`.
const SEED: [u8; 2] = [(18 << 3) | (PUBLIC >> 5), (PUBLIC & 31) << 3];

/// How long a [`Certify`] counts, and how far the node's clock may be off, in seconds.
pub const FRESH: i64 = 120;
/// The path of the Hub's route that answers a [`Certify`] with a [`Certified`].
pub const CERTIFY_PATH: &str = "/api/v1/nodes/bus-certificate";
const CERTIFY_CONTEXT: &[u8] = b"orbit-node-certify:v1\0";
const CERTIFIED_CONTEXT: &[u8] = b"orbit-node-certified:v1\0";

/// CRC-16/XMODEM.
fn checksum(bytes: &[u8]) -> [u8; 2] {
    let crc = bytes.iter().fold(0u16, |crc, byte| {
        (0..8).fold(crc ^ (u16::from(*byte) << 8), |crc, _| {
            let carry = crc & 0x8000 != 0;
            (crc << 1) ^ if carry { 0x1021 } else { 0 }
        })
    });
    crc.to_le_bytes()
}

fn encode(kind: &[u8], key: &[u8; 32]) -> String {
    let mut raw = Zeroizing::new([kind, key].concat());
    let sum = checksum(&raw);
    raw.extend_from_slice(&sum);
    BASE32_NOPAD.encode(&raw)
}

fn decode(kind: &[u8], text: &str) -> Option<Zeroizing<[u8; 32]>> {
    let raw = Zeroizing::new(BASE32_NOPAD.decode(text.as_bytes()).ok()?);
    let (body, sum) = raw.split_last_chunk::<2>()?;
    let key = body.strip_prefix(kind)?;
    (checksum(body) == *sum).then_some(())?;
    Some(Zeroizing::new(key.try_into().ok()?))
}

/// The private half, which only the node holds.
pub struct NodeKey(SigningKey);

impl std::fmt::Debug for NodeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NodeKey")
    }
}

impl NodeKey {
    /// A new key.
    ///
    /// # Errors
    /// The OS has no randomness.
    pub fn generate() -> Result<Self, getrandom::Error> {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(seed.as_mut_slice())?;
        Ok(Self(SigningKey::from_bytes(&seed)))
    }

    /// Reads a seed. None when it is none, or is damaged.
    #[must_use]
    pub fn from_seed(text: &str) -> Option<Self> {
        decode(&SEED, text).map(|seed| Self(SigningKey::from_bytes(&seed)))
    }

    /// The seed to store, privately.
    #[must_use]
    pub fn seed(&self) -> Zeroizing<String> {
        let seed = Zeroizing::new(self.0.to_bytes());
        Zeroizing::new(encode(&SEED, &seed))
    }

    /// The public half, which the Hub records.
    #[must_use]
    pub fn public(&self) -> String {
        encode(&[PUBLIC], &self.0.verifying_key().to_bytes())
    }

    /// Signs `message`. It starts with a context that nothing else this key signs starts with.
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.0.sign(message).to_bytes()
    }
}

/// Whether the node with the `public` key signed `message`.
#[must_use]
pub fn verify(public: &str, message: &[u8], signature: &[u8]) -> bool {
    let (Some(key), Ok(signature)) = (decode(&[PUBLIC], public), Signature::from_slice(signature))
    else {
        return false;
    };
    VerifyingKey::from_bytes(&key).is_ok_and(|key| key.verify_strict(message, &signature).is_ok())
}

fn forwarder_message(prefix: &str, node: &str) -> Vec<u8> {
    format!("orbit.ai_router.forwarder.v1:{prefix}:{node}").into_bytes()
}

/// The proof the node's forwarder shows the Hub with what it forwards for an Instance: unpadded base64url.
#[must_use]
pub fn forwarder_proof(key: &NodeKey, prefix: &str, node: &str) -> String {
    URL_SAFE_NO_PAD.encode(key.sign(&forwarder_message(prefix, node)))
}

/// Whether the node with the `public` key made `proof`.
#[must_use]
pub fn verify_forwarder(public: &str, prefix: &str, node: &str, proof: &str) -> bool {
    URL_SAFE_NO_PAD
        .decode(proof)
        .is_ok_and(|signature| verify(public, &forwarder_message(prefix, node), &signature))
}

/// A node asks for its certificate over the public half of a key it just made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Certify {
    /// The node's name.
    pub node: String,
    /// The key to certify, a PEM `PUBLIC KEY`.
    pub public_key: String,
    /// When the node asked, in Unix seconds.
    pub issued_at: i64,
    /// The node key's signature over all of it, in hexadecimal.
    pub signature: String,
}

/// What the Hub answers. The node trusts the root and goes to the endpoints in it, so it counts only with the signature of
/// the Hub key that the node pinned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Certified {
    /// The node's certificate, PEM.
    pub certificate: String,
    /// The Fleet Root CA certificate, PEM.
    pub root: String,
    /// Where the message bus is now, such as `quic://10.6.0.1:4470`.
    pub endpoints: Vec<String>,
    /// When it stops counting, with the certificate, in Unix seconds.
    pub expires_at: i64,
    /// The Hub key's signature over all of it and the request it answers, in hexadecimal.
    pub signature: String,
}

/// Every part with its length before it, so no two answers have one message.
fn certified_message(request: &Certify, answer: &Certified) -> Vec<u8> {
    let mut message = CERTIFIED_CONTEXT.to_vec();
    message.extend(answer.expires_at.to_be_bytes());
    let fixed = [
        &request.node,
        &request.public_key,
        &answer.certificate,
        &answer.root,
    ];
    for part in fixed.into_iter().chain(&answer.endpoints) {
        message.extend((part.len() as u64).to_be_bytes());
        message.extend(part.as_bytes());
    }
    message
}

impl Certified {
    /// The answer with the signature of the Hub's `key` for `request`.
    #[must_use]
    pub fn sign(mut self, key: &SigningKey, request: &Certify) -> Self {
        let signature = key.sign(&certified_message(request, &self));
        self.signature = data_encoding::HEXLOWER.encode(&signature.to_bytes());
        self
    }

    /// Whether the Hub with the public key `hub` answered `request` with it, and it counts at Unix time `now`.
    #[must_use]
    pub fn verify(&self, hub: &[u8; 32], request: &Certify, now: i64) -> bool {
        let signature = data_encoding::HEXLOWER.decode(self.signature.as_bytes());
        let signature = signature
            .ok()
            .and_then(|raw| Signature::from_slice(&raw).ok());
        let (Some(signature), Ok(key)) = (signature, VerifyingKey::from_bytes(hub)) else {
            return false;
        };
        now < self.expires_at
            && key
                .verify_strict(&certified_message(request, self), &signature)
                .is_ok()
    }
}

fn certify_message(node: &str, public_key: &str, issued_at: i64) -> Vec<u8> {
    // A name holds no zero byte, so no two requests have one message.
    let time = issued_at.to_be_bytes();
    [
        CERTIFY_CONTEXT,
        node.as_bytes(),
        b"\0",
        &time,
        public_key.as_bytes(),
    ]
    .concat()
}

impl Certify {
    /// A request of `node`, signed with its key at Unix time `now`.
    #[must_use]
    pub fn sign(key: &NodeKey, node: &str, public_key: &str, now: i64) -> Self {
        let signature = key.sign(&certify_message(node, public_key, now));
        Self {
            node: node.to_owned(),
            public_key: public_key.to_owned(),
            issued_at: now,
            signature: data_encoding::HEXLOWER.encode(&signature),
        }
    }

    /// Whether the node with the `public` key asked this around Unix time `now`.
    #[must_use]
    pub fn verify(&self, public: &str, now: i64) -> bool {
        let Ok(signature) = data_encoding::HEXLOWER.decode(self.signature.as_bytes()) else {
            return false;
        };
        let message = certify_message(&self.node, &self.public_key, self.issued_at);
        !self.node.contains('\0')
            && self.issued_at.abs_diff(now) <= FRESH.unsigned_abs()
            && verify(public, &message, &signature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key the former library wrote: the nodes keep the files they have.
    #[test]
    fn a_stored_seed_and_its_recorded_public_key_still_match() {
        let seed = "SUACSSL3UAHUDXKFSNVUZRF5UHPMWZ6BFDTJ7M6USDXIEDNPPQYYYCU3VY";
        let key = NodeKey::from_seed(seed).unwrap();
        assert_eq!(key.seed().as_str(), seed);
        assert_eq!(
            key.public(),
            "UDXU4RCSJNZOIQHZNWXHXORDPRTGNJAHAHFRGZNEEJCPQTT2M7NLCNF4"
        );
    }

    #[test]
    fn a_damaged_or_foreign_key_is_none() {
        let key = NodeKey::generate().unwrap();
        let seed = key.seed();
        assert!(seed.starts_with("SU") && key.public().starts_with('U'));
        assert_eq!(NodeKey::from_seed(&seed).unwrap().public(), key.public());
        let last = if seed.ends_with('A') { "B" } else { "A" };
        let damaged = format!("{}{last}", &seed[..seed.len() - 1]);
        let account = encode(&[18 << 3, 0], &[7; 32]);
        for bad in ["", "SU", &damaged, &account, &key.public()] {
            assert!(NodeKey::from_seed(bad).is_none());
        }
        assert!(!verify(&seed, b"m", &key.sign(b"m")));
        assert_eq!(format!("{key:?}"), "NodeKey");
    }

    #[test]
    fn a_request_counts_for_its_node_and_key_while_it_is_fresh() {
        let key = NodeKey::generate().unwrap();
        let request = Certify::sign(&key, "mini", "PEM", 1000);
        assert!(request.verify(&key.public(), 1000 + FRESH));
        assert!(request.verify(&key.public(), 1000 - FRESH));
        assert!(!request.verify(&key.public(), 1001 + FRESH));
        assert!(!request.verify(&key.public(), 999 - FRESH));
        assert!(!request.verify(&NodeKey::generate().unwrap().public(), 1000));
        let changed = |change: fn(&mut Certify)| {
            let mut other = request.clone();
            change(&mut other);
            other.verify(&key.public(), 1000)
        };
        assert!(!changed(|r| r.node = "beast".into()));
        assert!(!changed(|r| r.public_key = "OTHER".into()));
        assert!(!changed(|r| r.issued_at += 1));
        assert!(!changed(|r| r.signature.clear()));
    }

    #[test]
    fn an_answer_counts_only_as_the_hub_signed_it_for_this_request() {
        let hub = SigningKey::from_bytes(&[7; 32]);
        let public = hub.verifying_key().to_bytes();
        let request = Certify::sign(&NodeKey::generate().unwrap(), "mini", "PEM", 1000);
        let answer = Certified {
            certificate: "leaf".into(),
            root: "root".into(),
            endpoints: vec!["quic://10.6.0.1:4470".into()],
            expires_at: 2000,
            signature: String::new(),
        };
        assert!(!answer.verify(&public, &request, 1000), "it is not signed");
        let answer = answer.sign(&hub, &request);
        assert!(answer.verify(&public, &request, 1999));
        assert!(!answer.verify(&public, &request, 2000));
        let stranger = SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes();
        assert!(!answer.verify(&stranger, &request, 1000));
        let changed = |change: fn(&mut Certified)| {
            let mut other = answer.clone();
            change(&mut other);
            other.verify(&public, &request, 1000)
        };
        assert!(!changed(|a| a.root = "another".into()));
        assert!(!changed(|a| a.certificate = "another".into()));
        assert!(!changed(|a| a
            .endpoints
            .push("quic://10.6.0.9:4470".into())));
        assert!(!changed(|a| a.expires_at += 1));
        for (node, key) in [("beast", "PEM"), ("mini", "OTHER")] {
            let other = Certify::sign(&NodeKey::generate().unwrap(), node, key, 1000);
            assert!(!answer.verify(&public, &other, 1000));
        }
    }

    #[test]
    fn a_forwarders_proof_is_of_one_node_of_one_fleet() {
        let key = NodeKey::generate().unwrap();
        let proof = forwarder_proof(&key, "orbit", "mini");
        assert!(verify_forwarder(&key.public(), "orbit", "mini", &proof));
        for (prefix, node) in [("orbit", "beast"), ("alt", "mini")] {
            assert!(!verify_forwarder(&key.public(), prefix, node, &proof));
        }
        assert!(!verify_forwarder(
            &key.public(),
            "orbit",
            "mini",
            "no proof"
        ));
    }
}
