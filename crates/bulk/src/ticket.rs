//! Transfer tickets: what the Hub allows one transfer to move, signed with the Hub's ed25519 key. Every node holds the
//! public half in its configuration, so each end checks a ticket offline, also while the Hub restarts.
//!
//! `base64url(ticket JSON) "." base64url(signature)`. The signature covers [`CONTEXT`] and the first part's bytes: the
//! same key signs other Hub messages, and none of them can pass for a ticket.
//!
//! An end without a pinned key, or with another one than the ticket's signer, takes no ticket ([`Verified::check`]). A
//! ticket opens a transfer for whoever also proves to be its end, so its text appears in no log or error.

use std::net::SocketAddr;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::{Error, code, identity::Principal, valid_artifact, valid_sha256};

const CONTEXT: &[u8] = b"orbit-transfer-ticket:v1\0";
const VERSION: u8 = 1;
/// The longest ticket text read. It is parsed before the signer is known.
pub const MAX_LEN: usize = 8 * 1024;
/// How far this host's clock may run ahead of the Hub's.
const CLOCK_SKEW_SECS: i64 = 60;

/// What an artifact is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    InstanceExport,
    DatabaseServerArchive,
    SeedArchive,
    DatabaseDump,
    TaskBundle,
    MacosSigning,
    IosDelivery,
}

impl Kind {
    /// The most bytes one artifact of this kind holds. The Hub signs no ticket for more and no end takes one, so what a
    /// node says about its own artifact never decides how much another disk stores.
    #[must_use]
    pub const fn max_bytes(self) -> u64 {
        match self {
            Self::InstanceExport | Self::SeedArchive => 16 << 30,
            Self::DatabaseServerArchive => 64 << 30,
            Self::DatabaseDump => 4 << 30,
            Self::TaskBundle => 16 << 20,
            Self::MacosSigning => 512 << 20,
            Self::IosDelivery => 256 << 20,
        }
    }

    /// Whether a log may name an artifact of this kind and its size. A signing or delivery order gives its own words for both, and
    /// no parameter of such an order reaches a log.
    #[must_use]
    pub const fn is_named_in_logs(self) -> bool {
        !matches!(self, Self::MacosSigning | Self::IosDelivery)
    }
}

/// Who moves the bytes where. The bytes always go from `source` to `dest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// The destination node reads from the source node.
    PeerPull,
    /// The destination node reads from the Hub.
    HubDownload,
    /// The source node writes to the Hub.
    HubUpload,
}

/// One allowed transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    pub v: u8,
    pub ticket_id: String,
    pub artifact_id: String,
    pub kind: Kind,
    pub mode: Mode,
    /// The upload's name can be written once: a second ticket for it writes nothing.
    pub write_once: bool,
    pub source: Principal,
    pub dest: Principal,
    /// The artifact's SHA-256, when the Hub knows it. A node that uploads declares its own.
    pub sha256: Option<String>,
    pub max_bytes: u64,
    /// Unix seconds.
    pub issued_at: i64,
    pub expires_at: i64,
    /// Where to dial the end that listens, best first: its LAN address, then its WireGuard address.
    pub peer_endpoints: Vec<SocketAddr>,
}

impl Ticket {
    /// Signs the ticket. Only the Hub holds `key`.
    #[must_use]
    pub fn sign(&self, key: &SigningKey) -> String {
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).expect("a ticket serializes"));
        let signature = key.sign(&signed_bytes(&body));
        format!("{body}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()))
    }

    /// The version every ticket this build signs carries.
    #[must_use]
    pub const fn version() -> u8 {
        VERSION
    }
}

fn signed_bytes(body: &str) -> Vec<u8> {
    [CONTEXT, body.as_bytes()].concat()
}

/// A ticket whose signature, version, shape and lifetime were checked. Nothing else opens a transfer.
#[derive(Clone)]
pub struct Verified {
    ticket: Ticket,
    text: String,
}

/// Without the signed text.
impl std::fmt::Debug for Verified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verified")
            .field("ticket_id", &self.ticket.ticket_id)
            .field("artifact_id", &self.ticket.artifact_id)
            .finish_non_exhaustive()
    }
}

impl std::ops::Deref for Verified {
    type Target = Ticket;
    fn deref(&self) -> &Ticket {
        &self.ticket
    }
}

impl Verified {
    /// Checks `text` against the Hub's public key this end pinned, at Unix time `now`.
    ///
    /// # Errors
    /// [`code::HUB_KEY_MISSING`] without a pinned key, [`code::TICKET_INVALID`] also when another key signed it, or
    /// [`code::TICKET_EXPIRED`].
    pub fn check(text: &str, pinned: Option<&[u8; 32]>, now: i64) -> Result<Self, Error> {
        let hub_key = pinned.ok_or_else(|| {
            Error::refused(
                code::HUB_KEY_MISSING,
                "this end has not pinned the Hub's public key yet; converge its node",
            )
        })?;
        let invalid = |why: &str| Error::refused(code::TICKET_INVALID, why);
        if text.len() > MAX_LEN {
            return Err(invalid("the ticket is too long"));
        }
        let (body, signature) = text
            .split_once('.')
            .ok_or_else(|| invalid("the ticket has no signature"))?;
        let signature: [u8; 64] = URL_SAFE_NO_PAD
            .decode(signature)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| invalid("the signature is malformed"))?;
        VerifyingKey::from_bytes(hub_key)
            .and_then(|key| {
                key.verify_strict(&signed_bytes(body), &Signature::from_bytes(&signature))
            })
            .map_err(|_| invalid("the signature is not the Hub's"))?;
        let ticket: Ticket = URL_SAFE_NO_PAD
            .decode(body)
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .ok_or_else(|| invalid("the ticket is malformed"))?;
        if ticket.v != VERSION {
            return Err(invalid("the ticket has another version"));
        }
        let ends = match ticket.mode {
            Mode::PeerPull => ticket.source.is_node() && ticket.dest.is_node(),
            Mode::HubDownload => ticket.source == Principal::Hub && ticket.dest.is_node(),
            Mode::HubUpload => ticket.source.is_node() && ticket.dest == Principal::Hub,
        };
        if !ends
            || !valid_artifact(&ticket.artifact_id)
            || ticket.ticket_id.is_empty()
            || ticket.ticket_id.len() > 64
            || !(1..=ticket.kind.max_bytes()).contains(&ticket.max_bytes)
            || ticket.sha256.as_deref().is_some_and(|s| !valid_sha256(s))
        {
            return Err(invalid("the ticket contradicts itself"));
        }
        if now >= ticket.expires_at || now < ticket.issued_at - CLOCK_SKEW_SECS {
            return Err(Error::refused(
                code::TICKET_EXPIRED,
                "the ticket is not valid now",
            ));
        }
        Ok(Self {
            ticket,
            text: text.to_owned(),
        })
    }

    /// The signed text, as sent to the other end.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Checks that the transfer moves `bytes` bytes of content `sha256`, as the ticket allows.
    ///
    /// # Errors
    /// [`code::TOO_LARGE`] or [`code::WRONG_ARTIFACT`].
    pub fn admits(&self, sha256: &str, bytes: u64) -> Result<(), Error> {
        if bytes == 0 || bytes > self.max_bytes {
            return Err(Error::refused(
                code::TOO_LARGE,
                format_args!(
                    "the ticket allows 1 to {} bytes, not {bytes}",
                    self.max_bytes
                ),
            ));
        }
        if !valid_sha256(sha256) || self.sha256.as_deref().is_some_and(|want| want != sha256) {
            return Err(Error::refused(
                code::WRONG_ARTIFACT,
                "the ticket is for other content",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn key() -> SigningKey {
        SigningKey::from_bytes(&[7; 32])
    }

    pub(crate) fn ticket(now: i64) -> Ticket {
        Ticket {
            v: VERSION,
            ticket_id: "t-1".into(),
            artifact_id: "artifact-0001".into(),
            kind: Kind::InstanceExport,
            mode: Mode::PeerPull,
            write_once: false,
            source: Principal::Node("a".into()),
            dest: Principal::Node("b".into()),
            sha256: None,
            max_bytes: 100,
            issued_at: now,
            expires_at: now + 60,
            peer_endpoints: Vec::new(),
        }
    }

    fn code_of(text: &str, now: i64) -> String {
        Verified::check(text, Some(&key().verifying_key().to_bytes()), now)
            .unwrap_err()
            .code()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn a_signed_ticket_verifies_until_it_expires() {
        let text = ticket(1000).sign(&key());
        let public = key().verifying_key().to_bytes();
        assert_eq!(
            *Verified::check(&text, Some(&public), 1059).unwrap(),
            ticket(1000)
        );
        assert_eq!(code_of(&text, 1060), code::TICKET_EXPIRED);
        assert_eq!(code_of(&text, 900), code::TICKET_EXPIRED);
    }

    #[test]
    fn a_missing_or_another_pin_takes_no_ticket() {
        let text = ticket(1000).sign(&key());
        let refused = |pinned: Option<&[u8; 32]>| Verified::check(&text, pinned, 1000).unwrap_err();
        let other = SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes();
        for (pinned, code) in [
            (None, code::HUB_KEY_MISSING),
            (Some(&other), code::TICKET_INVALID),
            // No point of the curve, and one of small order.
            (Some(&[0xff; 32]), code::TICKET_INVALID),
            (Some(&[0; 32]), code::TICKET_INVALID),
        ] {
            assert_eq!(refused(pinned).code(), Some(code), "{pinned:?}");
        }
    }

    #[test]
    fn no_error_or_debug_output_holds_a_ticket_s_text() {
        let text = ticket(1000).sign(&key());
        let (body, signature) = text.split_once('.').unwrap();
        let public = key().verifying_key().to_bytes();
        let verified = Verified::check(&text, Some(&public), 1000).unwrap();
        let mut shown = vec![format!("{verified:?}")];
        for (text, pinned, now) in [
            (text.clone(), None, 1000),
            (text.clone(), Some(&[0xff; 32]), 1000),
            (text.clone(), Some(&public), 5000),
            (format!("{body}x.{signature}"), Some(&public), 1000),
            (format!("{body}.{signature}x"), Some(&public), 1000),
        ] {
            let error = Verified::check(&text, pinned, now).unwrap_err();
            shown.extend([format!("{error}"), format!("{error:?}")]);
        }
        for shown in shown {
            assert!(
                !shown.contains(body) && !shown.contains(signature),
                "{shown}"
            );
        }
    }

    #[test]
    fn a_changed_ticket_or_another_signed_message_is_refused() {
        let text = ticket(1000).sign(&key());
        let (_, signature) = text.split_once('.').unwrap();
        let mut forged = ticket(1000);
        forged.dest = Principal::Node("c".into());
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).unwrap());
        assert_eq!(
            code_of(&format!("{body}.{signature}"), 1000),
            code::TICKET_INVALID
        );
        // The same key's signature over the bare body, as another message kind could carry it.
        let body = text.split_once('.').unwrap().0;
        let bare = URL_SAFE_NO_PAD.encode(key().sign(body.as_bytes()).to_bytes());
        assert_eq!(
            code_of(&format!("{body}.{bare}"), 1000),
            code::TICKET_INVALID
        );
        assert_eq!(code_of("no-signature", 1000), code::TICKET_INVALID);
    }

    #[test]
    fn a_ticket_with_the_wrong_ends_or_name_is_refused() {
        for change in [
            |t: &mut Ticket| t.mode = Mode::HubUpload,
            |t: &mut Ticket| t.source = Principal::Hub,
            |t: &mut Ticket| t.artifact_id = "../etc".into(),
            |t: &mut Ticket| t.max_bytes = 0,
            |t: &mut Ticket| t.max_bytes = Kind::InstanceExport.max_bytes() + 1,
            |t: &mut Ticket| t.sha256 = Some("x".into()),
        ] {
            let mut ticket = ticket(1000);
            change(&mut ticket);
            assert_eq!(code_of(&ticket.sign(&key()), 1000), code::TICKET_INVALID);
        }
    }

    #[test]
    fn a_ticket_admits_only_its_size_and_digest() {
        let mut t = ticket(1000);
        t.sha256 = Some("a".repeat(64));
        let public = key().verifying_key().to_bytes();
        let v = Verified::check(&t.sign(&key()), Some(&public), 1000).unwrap();
        assert!(v.admits(&"a".repeat(64), 100).is_ok());
        assert_eq!(
            v.admits(&"a".repeat(64), 101).unwrap_err().code(),
            Some(code::TOO_LARGE)
        );
        assert_eq!(
            v.admits(&"a".repeat(64), 0).unwrap_err().code(),
            Some(code::TOO_LARGE)
        );
        assert_eq!(
            v.admits(&"b".repeat(64), 1).unwrap_err().code(),
            Some(code::WRONG_ARTIFACT)
        );
    }
}
