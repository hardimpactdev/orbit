//! Admits a viewer with a Hub connect token.
//!
//! [`orbit_proto::remote_control::verify`] checks the signature, version, scope, Instance and
//! expiry. On top of it, [`Gate::admit`]:
//!
//! - refuses a token whose `iat` is at or before the service's start, compared in milliseconds
//!   (`iat` is whole seconds, so `iat * 1000`). A token from before a restart can never be
//!   replayed against the new process, whose `jti` memory is empty. A token minted in the same
//!   second as the start counts as before it; the client asks the Hub for a fresh one.
//! - accepts each `jti` once, atomically, and remembers it until `exp` plus the clock skew has
//!   passed, when [`verify`] refuses the token anyway.

use std::{collections::HashMap, sync::Mutex};

use orbit_proto::remote_control::{CLOCK_SKEW_SECS, Claims, Rejection, verify};

/// Accepted `jti`s the gate remembers at once. Each lives at most about 65 seconds and the Hub
/// signs every one, so this is never reached in use; past it, connections are refused rather than
/// letting memory grow.
const MAX_REMEMBERED: usize = 4096;

/// The Hub key and Instance the service checks tokens against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trust {
    pub hub_key: [u8; 32],
    pub instance_id: u64,
}

/// Why a token was refused. Each maps to a `401`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No `Authorization: Bearer` header.
    Missing,
    WrongPeer,
    /// `hub.pub` or `instance.json` is missing or invalid: every token is refused.
    NotConfigured,
    /// The verifier refused it.
    Token(Rejection),
    /// Issued at or before this process started.
    BeforeStart,
    /// Its `jti` was accepted before.
    Replayed,
    /// Too many tokens are remembered.
    Busy,
}

impl Refusal {
    /// The short code a `401` body carries.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::WrongPeer => "wrong_peer",
            Self::Missing => "missing_token",
            Self::NotConfigured => "not_configured",
            Self::Token(Rejection::Malformed) => "malformed_token",
            Self::Token(Rejection::BadSignature) => "bad_signature",
            Self::Token(Rejection::UnknownVersion) => "unknown_version",
            Self::Token(Rejection::UnknownScope) => "unknown_scope",
            Self::Token(Rejection::WrongNode) => "wrong_node",
            Self::Token(Rejection::WrongInstance) => "wrong_instance",
            Self::Token(Rejection::Expired) => "expired",
            Self::BeforeStart => "issued_before_start",
            Self::Replayed => "replayed",
            Self::Busy => "busy",
        }
    }
}

/// Checks tokens and remembers the ones it accepted.
#[derive(Debug)]
pub struct Gate {
    /// When this process started, Unix milliseconds.
    started_ms: i64,
    /// Accepted `jti` → the Unix second after which it may be forgotten.
    seen: Mutex<HashMap<String, i64>>,
}

impl Gate {
    #[must_use]
    pub fn new(started_ms: i64) -> Self {
        Self {
            started_ms,
            seen: Mutex::new(HashMap::new()),
        }
    }

    /// Admits `token` for `trust` at `now_ms` (Unix milliseconds), consuming its `jti`.
    ///
    /// # Errors
    /// Why the token was refused.
    pub fn admit(
        &self,
        token: &str,
        trust: Option<&Trust>,
        now_ms: i64,
    ) -> Result<Claims, Refusal> {
        let trust = trust.ok_or(Refusal::NotConfigured)?;
        // `load_instance` keeps the id within i64.
        let instance = i64::try_from(trust.instance_id).map_err(|_| Refusal::NotConfigured)?;
        let now = now_ms.div_euclid(1000);
        let claims = verify(token, &trust.hub_key, instance, now).map_err(Refusal::Token)?;
        self.consume(claims.iat, claims.exp, &claims.jti, now)?;
        Ok(claims)
    }

    pub(crate) fn consume(&self, iat: i64, exp: i64, jti: &str, now: i64) -> Result<(), Refusal> {
        if iat.saturating_mul(1000) <= self.started_ms {
            return Err(Refusal::BeforeStart);
        }
        let mut seen = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        seen.retain(|_, forget_after| *forget_after >= now);
        if seen.contains_key(jti) {
            return Err(Refusal::Replayed);
        }
        if seen.len() >= MAX_REMEMBERED {
            return Err(Refusal::Busy);
        }
        seen.insert(jti.to_owned(), exp.saturating_add(CLOCK_SKEW_SECS));
        Ok(())
    }

    /// How many `jti`s are remembered now.
    #[cfg(test)]
    pub(crate) fn remembered(&self) -> usize {
        self.seen.lock().map(|s| s.len()).unwrap_or_default()
    }
}

/// The bearer token in an `Authorization` header value.
#[must_use]
pub fn bearer(header: Option<&str>) -> Option<&str> {
    let value = header?.trim();
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

#[cfg(test)]
pub(crate) mod tests {
    use ed25519_dalek::{Signer as _, SigningKey};
    use orbit_proto::remote_control::{LIFETIME_SECS, Scope, VERSION, encode};

    use super::*;

    pub(crate) const NOW: i64 = 1_766_000_000;
    pub(crate) const INSTANCE: u64 = 263;

    pub(crate) fn key(byte: u8) -> SigningKey {
        SigningKey::from_bytes(&[byte; 32])
    }

    pub(crate) fn trust(key: &SigningKey) -> Trust {
        Trust {
            hub_key: key.verifying_key().to_bytes(),
            instance_id: INSTANCE,
        }
    }

    /// A token for `instance` issued at `iat` with nonce `jti`.
    pub(crate) fn token(key: &SigningKey, instance: u64, iat: i64, jti: &str) -> String {
        let claims = Claims {
            v: VERSION,
            instance_id: i64::try_from(instance).unwrap(),
            node: "laptop".into(),
            wireguard_ip: "10.44.0.13".into(),
            scope: Scope::Control,
            iat,
            exp: iat + LIFETIME_SECS,
            jti: jti.into(),
        };
        encode(&claims, |body| key.sign(body).to_bytes())
    }

    /// A gate that started one second before `NOW`.
    fn gate() -> Gate {
        Gate::new((NOW - 1) * 1000)
    }

    #[test]
    fn a_valid_token_is_accepted_once() {
        let key = key(7);
        let gate = gate();
        let token = token(&key, INSTANCE, NOW, "jti-1");
        let claims = gate.admit(&token, Some(&trust(&key)), NOW * 1000).unwrap();
        assert_eq!(claims.jti, "jti-1");
        assert_eq!(
            gate.admit(&token, Some(&trust(&key)), NOW * 1000 + 10),
            Err(Refusal::Replayed),
            "single use"
        );
    }

    #[test]
    fn bad_signature_other_instance_and_expired_are_refused() {
        let key = key(7);
        let gate = gate();
        let now = NOW * 1000;
        assert_eq!(
            gate.admit(
                &token(&super::tests::key(8), INSTANCE, NOW, "a"),
                Some(&trust(&key)),
                now
            ),
            Err(Refusal::Token(Rejection::BadSignature))
        );
        assert_eq!(
            gate.admit(
                &token(&key, INSTANCE + 1, NOW, "b"),
                Some(&trust(&key)),
                now
            ),
            Err(Refusal::Token(Rejection::WrongInstance))
        );
        let late = (NOW + LIFETIME_SECS + CLOCK_SKEW_SECS + 1) * 1000;
        assert_eq!(
            gate.admit(&token(&key, INSTANCE, NOW, "c"), Some(&trust(&key)), late),
            Err(Refusal::Token(Rejection::Expired))
        );
        assert_eq!(
            gate.admit("nope", Some(&trust(&key)), now),
            Err(Refusal::Token(Rejection::Malformed))
        );
        assert_eq!(gate.remembered(), 0, "refused tokens consume nothing");
    }

    #[test]
    fn tokens_issued_at_or_before_the_start_are_refused() {
        let key = key(7);
        let token = token(&key, INSTANCE, NOW, "x");
        let now = NOW * 1000 + 2000;
        // Issued a second before the start.
        assert_eq!(
            Gate::new(NOW * 1000 + 1000).admit(&token, Some(&trust(&key)), now),
            Err(Refusal::BeforeStart)
        );
        // Issued in the same millisecond the service started.
        assert_eq!(
            Gate::new(NOW * 1000).admit(&token, Some(&trust(&key)), now),
            Err(Refusal::BeforeStart)
        );
        // Issued within the start's second, after its first millisecond: still at or before.
        assert_eq!(
            Gate::new(NOW * 1000 + 999).admit(&token, Some(&trust(&key)), now),
            Err(Refusal::BeforeStart)
        );
        // One millisecond after the start.
        assert!(
            Gate::new(NOW * 1000 - 1)
                .admit(&token, Some(&trust(&key)), now)
                .is_ok()
        );
    }

    #[test]
    fn nothing_is_admitted_without_trust() {
        let key = key(7);
        assert_eq!(
            gate().admit(&token(&key, INSTANCE, NOW, "x"), None, NOW * 1000),
            Err(Refusal::NotConfigured)
        );
    }

    #[test]
    fn single_use_holds_under_concurrent_admits() {
        let key = key(7);
        let gate = std::sync::Arc::new(gate());
        let token = token(&key, INSTANCE, NOW, "shared");
        let trust = trust(&key);
        let accepted: usize = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|_| scope.spawn(|| gate.admit(&token, Some(&trust), NOW * 1000).is_ok()))
                .collect();
            handles
                .into_iter()
                .map(|h| usize::from(h.join().unwrap()))
                .sum()
        });
        assert_eq!(accepted, 1, "exactly one admit wins");
    }

    #[test]
    fn remembered_nonces_are_forgotten_after_they_expire() {
        let key = key(7);
        let gate = gate();
        gate.admit(
            &token(&key, INSTANCE, NOW, "old"),
            Some(&trust(&key)),
            NOW * 1000,
        )
        .unwrap();
        assert_eq!(gate.remembered(), 1);
        let later = NOW + LIFETIME_SECS + CLOCK_SKEW_SECS + 1;
        gate.admit(
            &token(&key, INSTANCE, later, "new"),
            Some(&trust(&key)),
            later * 1000,
        )
        .unwrap();
        assert_eq!(gate.remembered(), 1, "the expired nonce went");
    }

    #[test]
    fn bearer_reads_the_token() {
        assert_eq!(bearer(Some("Bearer abc.def")), Some("abc.def"));
        assert_eq!(bearer(Some("bearer  abc")), Some("abc"));
        assert_eq!(bearer(Some("Basic abc")), None);
        assert_eq!(bearer(Some("Bearer ")), None);
        assert_eq!(bearer(None), None);
    }
}
