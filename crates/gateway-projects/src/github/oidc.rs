//! GitHub Actions OIDC RS256 JWT verification (`ci:runner-lease`).
//!
//! Verifies short-lived GitHub Actions OIDC JWTs directly with `ring`'s `RSA_PKCS1_2048_8192_SHA256`
//! against GitHub's JWKS (`https://token.actions.githubusercontent.com/.well-known/jwks`), with an
//! in-memory JWKS cache and rate-limited unknown-`kid` refresh. Never logs or returns raw tokens.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde::Deserialize;
use tokio::sync::RwLock;

/// Canonical GitHub Actions OIDC issuer.
pub const DEFAULT_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// Default GitHub Actions JWKS endpoint.
pub const DEFAULT_JWKS_URL: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";

/// Default OIDC audience required for CI runner lease requests.
pub const DEFAULT_AUDIENCE: &str = "orbit-ci-lease";

/// Clock-skew tolerance for `exp` and `nbf` validation.
const CLOCK_SKEW_SECS: i64 = 30;

/// Maximum future skew tolerated on `iat`.
const MAX_FUTURE_IAT_SECS: i64 = 300;

/// Normal JWKS cache lifetime.
const JWKS_TTL: Duration = Duration::from_secs(6 * 3600);

/// Minimum spacing between forced JWKS refreshes on unknown `kid` (blocks `kid`-flood DoS).
const JWKS_MIN_REFRESH: Duration = Duration::from_secs(60);

/// Maximum accepted JWKS response body size.
const JWKS_BODY_LIMIT: usize = 64 * 1024;

/// Maximum accepted Bearer JWT length.
const MAX_TOKEN_LEN: usize = 16 * 1024;

/// Verified claims extracted from a GitHub Actions OIDC JWT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcClaims {
    pub iss: String,
    pub sub: String,
    pub repository: String,
    pub repository_id: i64,
    pub run_id: i64,
    pub run_attempt: i64,
    pub event_name: String,
    pub git_ref: String,
    pub sha: String,
    pub actor: String,
    pub actor_id: String,
    pub job_workflow_ref: String,
}

/// Why OIDC verification failed. Never carries raw tokens or cryptographic material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OidcError {
    Malformed,
    UnsupportedAlgorithm,
    UnknownKey,
    InvalidSignature,
    InvalidIssuer,
    InvalidAudience,
    Expired,
    NotYetValid,
    InvalidRepository,
    InvalidWorkflow,
    InvalidRunIdentity,
    JwksUnavailable,
}

impl std::fmt::Display for OidcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Malformed => "malformed GitHub OIDC token",
            Self::UnsupportedAlgorithm => "unsupported JWT algorithm; RS256 required",
            Self::UnknownKey => "OIDC signing key not found in JWKS",
            Self::InvalidSignature => "invalid OIDC JWT signature",
            Self::InvalidIssuer => "unexpected OIDC issuer",
            Self::InvalidAudience => "unexpected OIDC audience",
            Self::Expired => "OIDC token has expired",
            Self::NotYetValid => "OIDC token is not yet valid",
            Self::InvalidRepository => "OIDC token repository does not match allowed repository",
            Self::InvalidWorkflow => "OIDC token workflow does not match allowed workflow",
            Self::InvalidRunIdentity => "OIDC token lacks valid run_id or run_attempt",
            Self::JwksUnavailable => "could not fetch GitHub Actions OIDC JWKS",
        })
    }
}

impl std::error::Error for OidcError {}

#[derive(Debug, Clone)]
struct RsaJwk {
    n: Vec<u8>,
    e: Vec<u8>,
}

#[derive(Debug, Default)]
struct CachedJwks {
    keys: HashMap<String, RsaJwk>,
    fetched_at: Option<Instant>,
    last_refresh_attempt: Option<Instant>,
}

/// Shared in-memory cache of GitHub Actions OIDC RSA public keys.
#[derive(Debug, Clone, Default)]
pub struct JwksCache {
    inner: Arc<RwLock<CachedJwks>>,
}

impl JwksCache {
    pub fn new() -> Self {
        Self::default()
    }

    async fn get_key(&self, jwks_url: &str, kid: &str) -> Result<RsaJwk, OidcError> {
        let now = Instant::now();
        let (cached_hit, stale, can_refresh) = {
            let guard = self.inner.read().await;
            let hit = guard.keys.get(kid).cloned();
            let stale = guard
                .fetched_at
                .is_none_or(|t| now.saturating_duration_since(t) >= JWKS_TTL);
            let can_refresh = guard
                .last_refresh_attempt
                .is_none_or(|t| now.saturating_duration_since(t) >= JWKS_MIN_REFRESH);
            (hit, stale, can_refresh)
        };

        if let Some(key) = cached_hit
            && !stale
        {
            return Ok(key);
        }

        if !stale && !can_refresh {
            return Err(OidcError::UnknownKey);
        }

        // Refresh under write lock (double-check after acquiring).
        let mut guard = self.inner.write().await;
        let now = Instant::now();
        let still_stale = guard
            .fetched_at
            .is_none_or(|t| now.saturating_duration_since(t) >= JWKS_TTL);
        if let Some(key) = guard.keys.get(kid).cloned()
            && !still_stale
        {
            return Ok(key);
        }
        let still_can_refresh = guard
            .last_refresh_attempt
            .is_none_or(|t| now.saturating_duration_since(t) >= JWKS_MIN_REFRESH);
        if !still_stale && !still_can_refresh {
            return Err(OidcError::UnknownKey);
        }

        guard.last_refresh_attempt = Some(now);
        match fetch_jwks(jwks_url).await {
            Ok(keys) => {
                guard.keys = keys;
                guard.fetched_at = Some(Instant::now());
                guard.keys.get(kid).cloned().ok_or(OidcError::UnknownKey)
            }
            Err(err) => {
                // If we already had a cached key and only refreshed because TTL lapsed, fall back
                // to the cached key rather than breaking CI during a transient JWKS blip.
                if let Some(key) = guard.keys.get(kid).cloned() {
                    return Ok(key);
                }
                Err(err)
            }
        }
    }
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: Option<String>,
    kid: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    Single(String),
    Multiple(Vec<String>),
}

impl Audience {
    fn contains(&self, expected: &str) -> bool {
        match self {
            Self::Single(v) => v == expected,
            Self::Multiple(list) => list.iter().any(|v| v == expected),
        }
    }
}

#[derive(Deserialize)]
struct RawClaims {
    iss: Option<String>,
    aud: Option<Audience>,
    sub: Option<String>,
    exp: Option<i64>,
    nbf: Option<i64>,
    iat: Option<i64>,
    repository: Option<String>,
    repository_id: Option<String>,
    run_id: Option<String>,
    run_attempt: Option<String>,
    event_name: Option<String>,
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    sha: Option<String>,
    actor: Option<String>,
    actor_id: Option<String>,
    job_workflow_ref: Option<String>,
}

#[derive(Deserialize)]
struct JwksDocument {
    keys: Vec<RawJwk>,
}

#[derive(Deserialize)]
struct RawJwk {
    kty: Option<String>,
    kid: Option<String>,
    alg: Option<String>,
    #[serde(rename = "use")]
    key_use: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

/// Verifies a GitHub Actions OIDC JWT and returns its validated claims.
#[allow(clippy::too_many_arguments)]
pub async fn verify_github_oidc_token(
    token: &str,
    expected_issuer: &str,
    expected_audience: &str,
    expected_repository_id: i64,
    expected_workflow_prefix: &str,
    jwks_url: &str,
    cache: &JwksCache,
    now: DateTime<Utc>,
) -> Result<OidcClaims, OidcError> {
    if token.is_empty() || token.len() > MAX_TOKEN_LEN {
        return Err(OidcError::Malformed);
    }

    let mut parts = token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(OidcError::Malformed);
    };

    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64)
        .map_err(|_| OidcError::Malformed)?;
    let header: JwtHeader =
        serde_json::from_slice(&header_bytes).map_err(|_| OidcError::Malformed)?;

    if header.alg.as_deref() != Some("RS256") {
        return Err(OidcError::UnsupportedAlgorithm);
    }
    let kid = header
        .kid
        .as_deref()
        .filter(|k| !k.is_empty() && k.len() <= 128)
        .ok_or(OidcError::Malformed)?;

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| OidcError::Malformed)?;
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| OidcError::Malformed)?;

    let jwk = cache.get_key(jwks_url, kid).await?;
    let signing_input = format!("{header_b64}.{payload_b64}");
    let public_key = RsaPublicKeyComponents {
        n: jwk.n.as_slice(),
        e: jwk.e.as_slice(),
    };
    public_key
        .verify(
            &RSA_PKCS1_2048_8192_SHA256,
            signing_input.as_bytes(),
            &sig_bytes,
        )
        .map_err(|_| OidcError::InvalidSignature)?;

    let raw: RawClaims =
        serde_json::from_slice(&payload_bytes).map_err(|_| OidcError::Malformed)?;

    if raw.iss.as_deref() != Some(expected_issuer) {
        return Err(OidcError::InvalidIssuer);
    }
    if !raw
        .aud
        .as_ref()
        .is_some_and(|aud| aud.contains(expected_audience))
    {
        return Err(OidcError::InvalidAudience);
    }

    let now_ts = now.timestamp();
    let exp = raw.exp.ok_or(OidcError::Malformed)?;
    if now_ts > exp.saturating_add(CLOCK_SKEW_SECS) {
        return Err(OidcError::Expired);
    }
    if let Some(nbf) = raw.nbf
        && now_ts.saturating_add(CLOCK_SKEW_SECS) < nbf
    {
        return Err(OidcError::NotYetValid);
    }
    if let Some(iat) = raw.iat
        && iat > now_ts.saturating_add(MAX_FUTURE_IAT_SECS)
    {
        return Err(OidcError::NotYetValid);
    }

    let repository_id = raw
        .repository_id
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or(OidcError::InvalidRepository)?;
    if repository_id != expected_repository_id {
        return Err(OidcError::InvalidRepository);
    }

    let job_workflow_ref = raw.job_workflow_ref.ok_or(OidcError::InvalidWorkflow)?;
    if !job_workflow_ref.starts_with(expected_workflow_prefix) {
        return Err(OidcError::InvalidWorkflow);
    }

    let run_id = raw
        .run_id
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .ok_or(OidcError::InvalidRunIdentity)?;
    let run_attempt = raw
        .run_attempt
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|att| *att > 0)
        .ok_or(OidcError::InvalidRunIdentity)?;

    Ok(OidcClaims {
        iss: expected_issuer.to_owned(),
        sub: raw.sub.unwrap_or_default(),
        repository: raw.repository.unwrap_or_default(),
        repository_id,
        run_id,
        run_attempt,
        event_name: raw.event_name.unwrap_or_default(),
        git_ref: raw.git_ref.unwrap_or_default(),
        sha: raw.sha.unwrap_or_default(),
        actor: raw.actor.unwrap_or_default(),
        actor_id: raw.actor_id.unwrap_or_default(),
        job_workflow_ref,
    })
}

fn valid_jwks_url(url: &str) -> bool {
    url.starts_with("https://")
        || url.starts_with("http://127.0.0.1:")
        || url.starts_with("http://[::1]:")
}

async fn fetch_jwks(jwks_url: &str) -> Result<HashMap<String, RsaJwk>, OidcError> {
    if !valid_jwks_url(jwks_url) {
        return Err(OidcError::JwksUnavailable);
    }

    let client = orbit_http::HardenedClient::new(Duration::from_secs(3), Duration::from_secs(5))
        .builder()
        .build()
        .map_err(|_| OidcError::JwksUnavailable)?;

    let response = client
        .get(jwks_url)
        .header(reqwest::header::USER_AGENT, "orbit-gateway")
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|_| OidcError::JwksUnavailable)?;
    if !response.status().is_success() {
        return Err(OidcError::JwksUnavailable);
    }

    let body = orbit_http::read_bounded_bytes(response, JWKS_BODY_LIMIT)
        .await
        .map_err(|_| OidcError::JwksUnavailable)?;

    let doc: JwksDocument =
        serde_json::from_slice(&body).map_err(|_| OidcError::JwksUnavailable)?;
    let mut keys = HashMap::new();
    for raw in doc.keys {
        if raw.kty.as_deref() != Some("RSA") {
            continue;
        }
        if let Some(alg) = raw.alg.as_deref()
            && alg != "RS256"
        {
            continue;
        }
        if let Some(key_use) = raw.key_use.as_deref()
            && key_use != "sig"
        {
            continue;
        }
        let (Some(kid), Some(n_b64), Some(e_b64)) = (raw.kid, raw.n, raw.e) else {
            continue;
        };
        if kid.is_empty() {
            continue;
        }
        let (Ok(n), Ok(e)) = (URL_SAFE_NO_PAD.decode(n_b64), URL_SAFE_NO_PAD.decode(e_b64)) else {
            continue;
        };
        if n.is_empty() || e.is_empty() {
            continue;
        }
        keys.insert(kid, RsaJwk { n, e });
    }
    if keys.is_empty() {
        return Err(OidcError::JwksUnavailable);
    }
    Ok(keys)
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use super::*;
    use ring::signature::{KeyPair as _, RSA_PKCS1_SHA256};

    /// Extracts `(n, e)` big-endian unsigned bytes from a DER-encoded PKCS#1 `RSAPublicKey`
    /// (`SEQUENCE { INTEGER n, INTEGER e }`).
    fn rsa_der_n_e(der: &[u8]) -> (&[u8], &[u8]) {
        fn read_len(buf: &[u8], i: &mut usize) -> usize {
            let b = buf[*i];
            *i += 1;
            if b & 0x80 == 0 {
                return b as usize;
            }
            let count = (b & 0x7f) as usize;
            let mut len = 0usize;
            for _ in 0..count {
                len = (len << 8) | (buf[*i] as usize);
                *i += 1;
            }
            len
        }
        fn read_uint<'a>(buf: &'a [u8], i: &mut usize) -> &'a [u8] {
            assert_eq!(buf[*i], 0x02, "expected DER INTEGER");
            *i += 1;
            let len = read_len(buf, i);
            let mut slice = &buf[*i..*i + len];
            *i += len;
            while slice.len() > 1 && slice[0] == 0 {
                slice = &slice[1..];
            }
            slice
        }
        let mut i = 0;
        assert_eq!(der[i], 0x30, "expected DER SEQUENCE");
        i += 1;
        let _seq_len = read_len(der, &mut i);
        let n = read_uint(der, &mut i);
        let e = read_uint(der, &mut i);
        (n, e)
    }

    pub fn test_rsa_key() -> ring::signature::RsaKeyPair {
        crate::github::rsa_key(crate::github::tests::TEST_KEY).expect("valid TEST_KEY")
    }

    pub fn jwks_json_for_key(kid: &str, key: &ring::signature::RsaKeyPair) -> String {
        let (n_bytes, e_bytes) = rsa_der_n_e(key.public_key().as_ref());
        let n = URL_SAFE_NO_PAD.encode(n_bytes);
        let e = URL_SAFE_NO_PAD.encode(e_bytes);
        serde_json::json!({
            "keys": [{
                "kty": "RSA",
                "kid": kid,
                "alg": "RS256",
                "use": "sig",
                "n": n,
                "e": e,
            }]
        })
        .to_string()
    }

    pub fn sign_oidc_jwt(
        kid: &str,
        key: &ring::signature::RsaKeyPair,
        claims: &serde_json::Value,
    ) -> String {
        let header = serde_json::json!({"alg": "RS256", "typ": "JWT", "kid": kid});
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string()),
        );
        let mut sig = vec![0; key.public().modulus_len()];
        key.sign(
            &RSA_PKCS1_SHA256,
            &ring::rand::SystemRandom::new(),
            input.as_bytes(),
            &mut sig,
        )
        .expect("sign");
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig))
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::*;
    use super::*;
    use axum::{Router, routing::get};
    use serde_json::json;

    async fn spawn_jwks(body: String) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = Router::new().route("/jwks", get(move || async move { body.clone() }));
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        format!("http://{addr}/jwks")
    }

    fn base_claims(now: DateTime<Utc>) -> serde_json::Value {
        json!({
            "iss": DEFAULT_ISSUER,
            "aud": DEFAULT_AUDIENCE,
            "sub": "repo:hardimpactdev/orbit:pull_request",
            "iat": now.timestamp() - 5,
            "nbf": now.timestamp() - 5,
            "exp": now.timestamp() + 300,
            "repository": "hardimpactdev/orbit",
            "repository_id": "1486801149",
            "run_id": "500123456",
            "run_attempt": "1",
            "event_name": "pull_request",
            "ref": "refs/pull/342/merge",
            "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "actor": "nckrtl",
            "actor_id": "18613261",
            "job_workflow_ref": "hardimpactdev/orbit/.github/workflows/ci.yml@refs/pull/342/merge"
        })
    }

    #[tokio::test]
    async fn verifies_valid_token_and_rejects_tampered_or_wrong_claims() {
        let key = test_rsa_key();
        let jwks_url = spawn_jwks(jwks_json_for_key("key-1", &key)).await;
        let cache = JwksCache::new();
        let now = Utc::now();
        let workflow_prefix = "hardimpactdev/orbit/.github/workflows/ci.yml@";

        let valid = sign_oidc_jwt("key-1", &key, &base_claims(now));
        let claims = verify_github_oidc_token(
            &valid,
            DEFAULT_ISSUER,
            DEFAULT_AUDIENCE,
            1_486_801_149,
            workflow_prefix,
            &jwks_url,
            &cache,
            now,
        )
        .await
        .expect("valid token");
        assert_eq!(claims.repository_id, 1_486_801_149);
        assert_eq!(claims.run_id, 500_123_456);
        assert_eq!(claims.run_attempt, 1);
        assert_eq!(claims.event_name, "pull_request");

        // Tampered payload fails signature check.
        let mut tampered_claims = base_claims(now);
        tampered_claims["run_id"] = json!("999");
        let parts: Vec<&str> = valid.split('.').collect();
        let tampered = format!(
            "{}.{}.{}",
            parts[0],
            URL_SAFE_NO_PAD.encode(tampered_claims.to_string()),
            parts[2]
        );
        assert_eq!(
            verify_github_oidc_token(
                &tampered,
                DEFAULT_ISSUER,
                DEFAULT_AUDIENCE,
                1_486_801_149,
                workflow_prefix,
                &jwks_url,
                &cache,
                now,
            )
            .await
            .unwrap_err(),
            OidcError::InvalidSignature
        );

        // Wrong audience fails.
        let mut wrong_aud = base_claims(now);
        wrong_aud["aud"] = json!("other-audience");
        assert_eq!(
            verify_github_oidc_token(
                &sign_oidc_jwt("key-1", &key, &wrong_aud),
                DEFAULT_ISSUER,
                DEFAULT_AUDIENCE,
                1_486_801_149,
                workflow_prefix,
                &jwks_url,
                &cache,
                now,
            )
            .await
            .unwrap_err(),
            OidcError::InvalidAudience
        );

        // Wrong repository_id fails.
        let mut wrong_repo = base_claims(now);
        wrong_repo["repository_id"] = json!("999999");
        assert_eq!(
            verify_github_oidc_token(
                &sign_oidc_jwt("key-1", &key, &wrong_repo),
                DEFAULT_ISSUER,
                DEFAULT_AUDIENCE,
                1_486_801_149,
                workflow_prefix,
                &jwks_url,
                &cache,
                now,
            )
            .await
            .unwrap_err(),
            OidcError::InvalidRepository
        );

        // Wrong workflow fails.
        let mut wrong_wf = base_claims(now);
        wrong_wf["job_workflow_ref"] =
            json!("hardimpactdev/orbit/.github/workflows/other.yml@refs/heads/main");
        assert_eq!(
            verify_github_oidc_token(
                &sign_oidc_jwt("key-1", &key, &wrong_wf),
                DEFAULT_ISSUER,
                DEFAULT_AUDIENCE,
                1_486_801_149,
                workflow_prefix,
                &jwks_url,
                &cache,
                now,
            )
            .await
            .unwrap_err(),
            OidcError::InvalidWorkflow
        );

        // Expired token fails.
        let mut expired = base_claims(now);
        expired["exp"] = json!(now.timestamp() - 120);
        assert_eq!(
            verify_github_oidc_token(
                &sign_oidc_jwt("key-1", &key, &expired),
                DEFAULT_ISSUER,
                DEFAULT_AUDIENCE,
                1_486_801_149,
                workflow_prefix,
                &jwks_url,
                &cache,
                now,
            )
            .await
            .unwrap_err(),
            OidcError::Expired
        );
    }
}
