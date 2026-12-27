//! MCP OAuth for outside agents: client registration, the pairing-code decision and the PKCE
//! code exchange. Reference: `apps/server/src/auth/McpOAuth.ts` and `mcpOAuthHttp.ts`.
//!
//! Served: register, a `pairing-code` decision with an app approval code, the token. Not
//! served: the browser approval page (`GET /oauth/mcp/authorize`, `POST /oauth/mcp/approval`),
//! browser-session approval and the `.well-known` metadata, since this server has no browser
//! sessions. `/mcp`'s 401 therefore names no `resource_metadata`.
//!
//! Conn Server offers no peer-link sign-in. A registration with [`MCP_PEER_LINK_SOFTWARE_ID`] is
//! always refused. A client id registered earlier as a peer link (its signed metadata still
//! says so) can no longer complete a `pairing-code` decision or a token exchange. A stored
//! peer-link pairing code, such as an upstream carry brings over, signs in nobody
//! (`AuthStore::consume_mcp_code`). Stored grants and files are left as they are.
//!
//! Registration keeps no state: the client id is its signed metadata, as in upstream. The signing
//! key lives in the upstream secret store (`mcp-oauth-signing-key`); its format is our own, so a
//! client id from one server is unknown to the other, which only means registering again.
//! Authorization codes live in memory for 60 s, at most [`MAX_PENDING_CODES`] at once.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
};

use conn_support::{base64, hmac::hmac_sha256, secret_store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::{self, AuthStore, ClientInfo, McpCodeError};

const SIGNING_SECRET_NAME: &str = "mcp-oauth-signing-key";
const AUTHORIZATION_CODE_TTL_MS: u64 = 60_000;
const MAX_CLIENT_NAME_CHARS: usize = 100;
const MAX_REDIRECT_URIS: usize = 10;
const MAX_REDIRECT_URI_LENGTH: usize = 512;
const MAX_UNBOUNDED_CLIENT_ID_REDIRECT_URIS: usize = 5;
const MAX_CLIENT_ID_LENGTH: usize = 10_240;
const DEFAULT_CLIENT_NAME: &str = "MCP client";
/// `MCP_PEER_LINK_SOFTWARE_ID`.
pub const MCP_PEER_LINK_SOFTWARE_ID: &str = "t3code-peer-link";
/// The answer to every peer-link registration: pairing is retired, and Orbit grants access.
pub const PEER_LINK_RETIRED_DESCRIPTION: &str =
    "Peer-link pairing is retired. Access between environments is managed through Orbit.";
/// The page error for a `pairing-code` decision from a client registered as a peer link.
const PEER_LINK_SIGN_IN_REFUSED: &str =
    "Peer-link sign-in is not offered. Register an outside agent client instead.";
/// Authorization codes waiting for their exchange. A code lives 60 s, so this bounds a burst.
const MAX_PENDING_CODES: usize = 256;
const TOO_MANY_SIGN_INS: &str = "Too many sign-ins are waiting. Try again in a minute.";

/// `issuer` and `resource` as the request reached this server (`McpOAuth.requestUrls`).
#[derive(Clone, Debug)]
pub struct Urls {
    pub issuer: String,
    pub resource: String,
}

impl Urls {
    /// From the `Host` header; `X-Forwarded-Proto: https` makes it https, as `requestUrl` does.
    pub fn from_host(host: Option<&str>, forwarded_https: bool) -> Self {
        let scheme = if forwarded_https { "https" } else { "http" };
        let origin = host
            .and_then(|host| url::Url::parse(&format!("{scheme}://{host}")).ok())
            .map(|url| url.origin().ascii_serialization())
            .filter(|origin| origin != "null")
            .unwrap_or_else(|| "http://localhost".to_owned());
        Self {
            resource: format!("{origin}/mcp"),
            issuer: origin,
        }
    }
}

/// A registered client, from its signed id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Client {
    pub client_id: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
    /// Set only for a client id registered as a peer link before Conn Server retired them: it
    /// parses, but can complete no decision or exchange. [`McpOAuth::register`] never sets it.
    pub peer_link: bool,
}

/// `AuthMcpRegistrationError` (400).
#[derive(Debug, PartialEq, Eq)]
pub struct RegistrationError {
    pub error: &'static str,
    pub description: String,
}

/// `AuthMcpTokenError` (400).
#[derive(Debug, PartialEq, Eq)]
pub struct TokenError {
    pub error: &'static str,
    pub description: String,
}

fn token_error(error: &'static str, description: &str) -> TokenError {
    TokenError {
        error,
        description: description.to_owned(),
    }
}

/// What a decision answers: a redirect for the client, or a page error
/// (`AuthMcpApprovalError`, 400) that never redirects.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Redirect(String),
    PageError(String),
}

#[derive(Debug, Default, Deserialize)]
pub struct Registration {
    pub client_name: Option<String>,
    pub software_id: Option<String>,
    pub redirect_uris: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AuthorizationRequest {
    pub response_type: Option<String>,
    pub client_id: Option<String>,
    pub redirect_uri: Option<String>,
    pub code_challenge: Option<String>,
    pub code_challenge_method: Option<String>,
    pub state: Option<String>,
    pub resource: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TokenRequest {
    pub grant_type: Option<String>,
    pub code: Option<String>,
    pub redirect_uri: Option<String>,
    pub client_id: Option<String>,
    pub code_verifier: Option<String>,
    pub resource: Option<String>,
}

/// A validated authorization request.
struct Authorization {
    client: Client,
    redirect_uri: String,
    code_challenge: String,
    state: Option<String>,
    resource: String,
    issuer: String,
}

struct PendingCode {
    client_id: String,
    client_name: String,
    redirect_uri: String,
    code_challenge: String,
    resource: String,
    access: String,
    session_ttl_ms: u64,
    expires_at_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct ClientIdPayload {
    v: u8,
    n: String,
    r: Vec<String>,
    /// `1` in a client id registered as a peer link, which is still read but never written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    p: Option<u8>,
}

pub struct McpOAuth {
    secrets_dir: PathBuf,
    key: Mutex<Option<[u8; 32]>>,
    codes: Mutex<HashMap<String, PendingCode>>,
    /// Slots taken by sign-ins whose pairing code is being spent; counted with `codes`.
    reserved: std::sync::atomic::AtomicUsize,
}

/// A pending-code slot held while a pairing code is spent; given back on drop.
struct Slot<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl std::fmt::Debug for McpOAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpOAuth").finish_non_exhaustive()
    }
}

impl McpOAuth {
    /// `secrets_dir` is the upstream secret store (`<state>/secrets`).
    pub fn new(secrets_dir: &Path) -> Self {
        Self {
            secrets_dir: secrets_dir.to_owned(),
            key: Mutex::new(None),
            codes: Mutex::new(HashMap::new()),
            reserved: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// The signing key, read or made once (`getOrCreateRandom`). Blocking file work: the
    /// routes call it on a blocking thread through [`Self::load_key`] first.
    pub fn load_key(&self) -> std::io::Result<()> {
        let mut key = crate::lock(&self.key);
        if key.is_some() {
            return Ok(());
        }
        let stored = secret_store::read(&self.secrets_dir, SIGNING_SECRET_NAME)?;
        let bytes = match stored {
            Some(bytes) if bytes.len() == 32 => bytes,
            _ => {
                let mut fresh = vec![0u8; 32];
                getrandom::fill(&mut fresh).map_err(std::io::Error::other)?;
                secret_store::write(&self.secrets_dir, SIGNING_SECRET_NAME, &fresh)?;
                fresh
            }
        };
        let mut out = [0u8; 32];
        out.copy_from_slice(bytes.get(..32).unwrap_or(&[0u8; 32]));
        *key = Some(out);
        Ok(())
    }

    fn sign(&self, domain: &str, payload: &str) -> Option<String> {
        let key = (*crate::lock(&self.key))?;
        Some(base64::url_encode(&hmac_sha256(
            &key,
            format!("{domain}.{payload}").as_bytes(),
        )))
    }

    /// `register`: checks the metadata and signs it into a client id. A peer-link registration
    /// (`software_id` [`MCP_PEER_LINK_SOFTWARE_ID`]) is always refused: Orbit manages access
    /// between environments.
    pub fn register(&self, metadata: Registration) -> Result<Client, RegistrationError> {
        if metadata.software_id.as_deref() == Some(MCP_PEER_LINK_SOFTWARE_ID) {
            return Err(RegistrationError {
                error: "invalid_client_metadata",
                description: PEER_LINK_RETIRED_DESCRIPTION.to_owned(),
            });
        }
        let raw = metadata.client_name.as_deref().unwrap_or("").trim();
        let name: String = if raw.is_empty() {
            DEFAULT_CLIENT_NAME.to_owned()
        } else {
            // `slice(0, 100)` counts UTF-16 units.
            take_utf16(raw, MAX_CLIENT_NAME_CHARS)
        };
        let redirect_uris = metadata.redirect_uris.unwrap_or_default();
        if redirect_uris.is_empty() || redirect_uris.len() > MAX_REDIRECT_URIS {
            return Err(RegistrationError {
                error: "invalid_redirect_uri",
                description: format!("Register between 1 and {MAX_REDIRECT_URIS} redirect URIs."),
            });
        }
        if !redirect_uris
            .iter()
            .all(|uri| parse_redirect(uri).is_some())
        {
            return Err(RegistrationError {
                error: "invalid_redirect_uri",
                description:
                    "Redirect URIs must be https, or http on localhost, 127.0.0.1 or [::1]."
                        .to_owned(),
            });
        }
        let body = base64::url_encode(
            serde_json::to_string(&ClientIdPayload {
                v: 1,
                n: name.clone(),
                r: redirect_uris.clone(),
                p: None,
            })
            .unwrap_or_default()
            .as_bytes(),
        );
        let Some(signature) = self.sign("mcp-client-id", &body) else {
            return Err(RegistrationError {
                error: "invalid_client_metadata",
                description: "The server could not register clients.".to_owned(),
            });
        };
        let client_id = format!("{body}.{signature}");
        if redirect_uris.len() > MAX_UNBOUNDED_CLIENT_ID_REDIRECT_URIS
            && client_id.len() > MAX_CLIENT_ID_LENGTH
        {
            return Err(RegistrationError {
                error: "invalid_redirect_uri",
                description: "Redirect URIs are too long to fit in an authorization request."
                    .to_owned(),
            });
        }
        Ok(Client {
            client_id,
            name,
            redirect_uris,
            peer_link: false,
        })
    }

    fn parse_client_id(&self, client_id: &str) -> Option<Client> {
        let mut parts = client_id.split('.');
        let (body, signature) = (parts.next()?, parts.next()?);
        if body.is_empty() || signature.is_empty() || parts.next().is_some() {
            return None;
        }
        let expected = self.sign("mcp-client-id", body)?;
        if !conn_support::hmac::constant_time_eq(expected.as_bytes(), signature.as_bytes()) {
            return None;
        }
        let json = base64::url_decode(body)?;
        let payload: ClientIdPayload = serde_json::from_slice(&json).ok()?;
        (payload.v == 1).then(|| Client {
            client_id: client_id.to_owned(),
            name: payload.n,
            redirect_uris: payload.r,
            peer_link: payload.p == Some(1),
        })
    }

    /// `validateAuthorization`: page errors never redirect; the rest go back to the client.
    fn validate(
        &self,
        urls: &Urls,
        request: &AuthorizationRequest,
    ) -> Result<Authorization, Decision> {
        let Some(client) = self.parse_client_id(request.client_id.as_deref().unwrap_or("")) else {
            return Err(Decision::PageError(
                "This sign-in link names an unknown app. Start the sign-in again from it."
                    .to_owned(),
            ));
        };
        let Some(redirect_uri) = request.redirect_uri.clone().filter(|uri| {
            client
                .redirect_uris
                .iter()
                .any(|r| redirect_matches(r, uri))
        }) else {
            return Err(Decision::PageError(
                "This sign-in link sends you to an address the app did not register.".to_owned(),
            ));
        };
        let fail = |error: &str, description: &str| {
            Decision::Redirect(redirect_with(
                &redirect_uri,
                &[
                    ("error", Some(error)),
                    ("error_description", Some(description)),
                    ("state", request.state.as_deref()),
                    ("iss", Some(&urls.issuer)),
                ],
            ))
        };
        if request.response_type.as_deref() != Some("code") {
            return Err(fail(
                "unsupported_response_type",
                "Only response_type=code is supported.",
            ));
        }
        let challenge = request.code_challenge.clone().filter(|c| {
            c.len() == 43
                && c.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        });
        let (Some("S256"), Some(code_challenge)) =
            (request.code_challenge_method.as_deref(), challenge)
        else {
            return Err(fail(
                "invalid_request",
                "PKCE with code_challenge_method=S256 is required.",
            ));
        };
        if !same_resource(urls, request.resource.as_deref()) {
            return Err(fail(
                "invalid_target",
                &format!("This server only issues tokens for {}.", urls.resource),
            ));
        }
        Ok(Authorization {
            client,
            redirect_uri,
            code_challenge,
            state: request.state.clone(),
            resource: urls.resource.clone(),
            issuer: urls.issuer.clone(),
        })
    }

    /// A slot for one more pending code, or `None` when [`MAX_PENDING_CODES`] unexpired codes
    /// and reserved slots already wait. Taken under the codes lock, so two sign-ins can never
    /// both take the last one.
    fn reserve_code(&self) -> Option<Slot<'_>> {
        use std::sync::atomic::Ordering;
        let now = conn_support::time::now_ms();
        let mut codes = crate::lock(&self.codes);
        codes.retain(|_, pending| pending.expires_at_ms > now);
        if codes.len() + self.reserved.load(Ordering::SeqCst) >= MAX_PENDING_CODES {
            return None;
        }
        self.reserved.fetch_add(1, Ordering::SeqCst);
        Some(Slot(&self.reserved))
    }

    /// `decision`: `deny`, or a `pairing-code` that this environment issued (an app approval
    /// code). A client registered as a peer link is refused, and so is a peer-link code.
    /// Browser-session approval needs a cookie session, which this server does not have.
    pub fn decide(
        &self,
        auth: &AuthStore,
        urls: &Urls,
        request: &AuthorizationRequest,
        decision: &Value,
    ) -> Decision {
        let authorization = match self.validate(urls, request) {
            Ok(authorization) => authorization,
            Err(decision) => return decision,
        };
        let redirect = |params: &[(&str, Option<&str>)]| {
            Decision::Redirect(redirect_with(&authorization.redirect_uri, params))
        };
        let access = match decision["_tag"].as_str() {
            Some("deny") => {
                return redirect(&[
                    ("error", Some("access_denied")),
                    ("state", authorization.state.as_deref()),
                    ("iss", Some(&authorization.issuer)),
                ]);
            }
            Some("pairing-code") => {
                let (Some(access), Some(code)) = (
                    decision["access"]
                        .as_str()
                        .filter(|a| auth::is_mcp_access(a)),
                    decision["code"].as_str(),
                ) else {
                    return Decision::PageError("Invalid decision.".to_owned());
                };
                // Before any code is looked at, so a refusal spends nothing.
                if authorization.client.peer_link {
                    return Decision::PageError(PEER_LINK_SIGN_IN_REFUSED.to_owned());
                }
                // Capacity first: a sign-in refused for it must not spend the user's code.
                let Some(slot) = self.reserve_code() else {
                    return Decision::PageError(TOO_MANY_SIGN_INS.to_owned());
                };
                // A stored peer-link code is refused here as an unknown or used code.
                match auth.consume_mcp_code(code, access) {
                    Ok(grant) => (grant, slot),
                    Err(McpCodeError::Storage) => {
                        return Decision::PageError(McpCodeError::Storage.message().to_owned());
                    }
                    Err(error) => return Decision::PageError(error.message().to_owned()),
                }
            }
            _ => {
                return Decision::PageError(
                    "Your session cannot approve this request. Enter a pairing code instead."
                        .to_owned(),
                );
            }
        };
        let (grant, slot) = access;
        let code = mint_code();
        let now = conn_support::time::now_ms();
        {
            // The slot reserved before the pairing code was spent becomes this code.
            let mut codes = crate::lock(&self.codes);
            codes.retain(|_, pending| pending.expires_at_ms > now);
            codes.insert(
                code.clone(),
                PendingCode {
                    client_id: authorization.client.client_id.clone(),
                    client_name: authorization.client.name.clone(),
                    redirect_uri: authorization.redirect_uri.clone(),
                    code_challenge: authorization.code_challenge.clone(),
                    resource: authorization.resource.clone(),
                    access: grant.access,
                    session_ttl_ms: grant.session_ttl_ms,
                    expires_at_ms: now.saturating_add(AUTHORIZATION_CODE_TTL_MS),
                },
            );
            drop(slot);
        }
        redirect(&[
            ("code", Some(&code)),
            ("state", authorization.state.as_deref()),
            ("iss", Some(&authorization.issuer)),
        ])
    }

    /// `exchangeCode`: a code is spent when presented, even when a later check fails.
    pub fn exchange(
        &self,
        auth: &AuthStore,
        urls: &Urls,
        token: &TokenRequest,
        client: ClientInfo,
    ) -> Result<Value, TokenError> {
        if token.grant_type.as_deref() != Some("authorization_code") {
            return Err(token_error(
                "unsupported_grant_type",
                "Only authorization_code is supported.",
            ));
        }
        let nonempty = |v: &Option<String>| v.clone().filter(|v| !v.is_empty());
        let (Some(code), Some(redirect_uri), Some(client_id), Some(verifier)) = (
            nonempty(&token.code),
            nonempty(&token.redirect_uri),
            nonempty(&token.client_id),
            nonempty(&token.code_verifier),
        ) else {
            return Err(token_error(
                "invalid_request",
                "code, redirect_uri, client_id and code_verifier are required.",
            ));
        };
        let Some(registered) = self.parse_client_id(&client_id) else {
            return Err(token_error("invalid_client", "The client is unknown."));
        };
        if registered.peer_link {
            // No decision issues a code to such a client any more; a code that is somehow
            // held for one is dropped and signs nobody in.
            crate::lock(&self.codes).remove(&code);
            return Err(token_error("invalid_client", PEER_LINK_SIGN_IN_REFUSED));
        }
        let pending = crate::lock(&self.codes).remove(&code);
        let now = conn_support::time::now_ms();
        let Some(pending) = pending.filter(|p| {
            p.expires_at_ms > now
                && p.client_id == client_id
                && p.redirect_uri == redirect_uri
                && p.resource == urls.resource
                && same_resource(urls, token.resource.as_deref())
                && pkce_verifies(&verifier, &p.code_challenge)
        }) else {
            return Err(token_error(
                "invalid_grant",
                "The authorization code is invalid or expired.",
            ));
        };
        let issued = auth
            .issue_mcp_client_session(
                &pending.client_name,
                &pending.access,
                false,
                client,
                pending.session_ttl_ms,
            )
            .map_err(|error| {
                eprintln!("conn-server: could not issue an MCP client session: {error}");
                token_error("invalid_grant", "The session could not be issued.")
            })?;
        Ok(json!({
            "access_token": issued.token,
            "token_type": "Bearer",
            "expires_in": issued.principal.expires_at_ms.saturating_sub(now) / 1000,
            "scope": auth::mcp_client_scopes(&pending.access).join(" "),
        }))
    }
}

/// The first `units` UTF-16 code units of `text`, as JavaScript's `slice` cuts.
fn take_utf16(text: &str, units: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        used += c.len_utf16();
        if used > units {
            break;
        }
        out.push(c);
    }
    out
}

fn mint_code() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    base64::url_encode(&bytes)
}

fn pkce_verifies(verifier: &str, challenge: &str) -> bool {
    let valid = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    valid
        && conn_support::hmac::constant_time_eq(
            base64::url_encode(&conn_support::hmac::sha256(verifier.as_bytes())).as_bytes(),
            challenge.as_bytes(),
        )
}

/// `parseRedirect`: https, or http on a loopback name; no fragment and no user info.
fn parse_redirect(value: &str) -> Option<url::Url> {
    if value.len() > MAX_REDIRECT_URI_LENGTH || value.contains('#') {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    let host = url.host_str().unwrap_or_default();
    let allowed = url.scheme() == "https"
        || (url.scheme() == "http" && matches!(host, "localhost" | "127.0.0.1" | "[::1]"));
    (allowed && url.username().is_empty() && url.password().is_none()).then_some(url)
}

/// Loopback redirects ignore the port (RFC 8252 §7.3); https ones match exactly.
fn redirect_matches(registered: &str, presented: &str) -> bool {
    let (Some(left), Some(right)) = (parse_redirect(registered), parse_redirect(presented)) else {
        return false;
    };
    if left.scheme() == "https" || right.scheme() == "https" {
        return left.as_str() == right.as_str();
    }
    left.host_str() == right.host_str()
        && left.path() == right.path()
        && left.query() == right.query()
}

fn same_resource(urls: &Urls, presented: Option<&str>) -> bool {
    let Some(presented) = presented else {
        return true;
    };
    if presented.contains('#') {
        return false;
    }
    let Ok(url) = url::Url::parse(presented) else {
        return false;
    };
    format!(
        "{}{}",
        url.origin().ascii_serialization(),
        url.path().trim_end_matches('/')
    ) == urls.resource
}

fn redirect_with(redirect_uri: &str, params: &[(&str, Option<&str>)]) -> String {
    let Ok(mut url) = url::Url::parse(redirect_uri) else {
        return redirect_uri.to_owned();
    };
    for (name, value) in params {
        if let Some(value) = value {
            // `searchParams.set`: replace any earlier value of the same name.
            let kept: Vec<(String, String)> = url
                .query_pairs()
                .filter(|(key, _)| key != name)
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            url.query_pairs_mut()
                .clear()
                .extend_pairs(kept)
                .append_pair(name, value);
        }
    }
    url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oauth() -> McpOAuth {
        let dir = std::env::temp_dir().join(format!("conn-oauth-{}", crate::auth::random_hex(6)));
        let oauth = McpOAuth::new(&dir);
        oauth.load_key().unwrap();
        oauth
    }

    fn urls() -> Urls {
        Urls::from_host(Some("127.0.0.1:3773"), false)
    }

    const REDIRECT: &str = "http://127.0.0.1/callback";

    /// An outside agent's client.
    fn agent(oauth: &McpOAuth) -> Client {
        oauth
            .register(Registration {
                client_name: Some("Outside agent".into()),
                software_id: None,
                redirect_uris: Some(vec![REDIRECT.into()]),
            })
            .unwrap()
    }

    /// A client id as one registered before Conn Server retired peer links: signed, and marked
    /// `p: 1`. `register` no longer makes one, so the test signs it by hand.
    fn historical_peer_client(oauth: &McpOAuth) -> Client {
        let body = base64::url_encode(
            serde_json::to_string(&ClientIdPayload {
                v: 1,
                n: "Upstream · other".into(),
                r: vec![REDIRECT.into()],
                p: Some(1),
            })
            .unwrap()
            .as_bytes(),
        );
        let signature = oauth.sign("mcp-client-id", &body).unwrap();
        let client = oauth
            .parse_client_id(&format!("{body}.{signature}"))
            .expect("the signed historical client id parses");
        assert!(client.peer_link, "the id still says it was a peer link");
        client
    }

    fn authorization(client: &Client, challenge: &str) -> AuthorizationRequest {
        AuthorizationRequest {
            response_type: Some("code".into()),
            client_id: Some(client.client_id.clone()),
            redirect_uri: Some(REDIRECT.into()),
            code_challenge: Some(challenge.into()),
            code_challenge_method: Some("S256".into()),
            state: Some("s".into()),
            resource: Some("http://127.0.0.1:3773/mcp".into()),
        }
    }

    /// Two sign-ins at the last free slot: only one may spend its code (Codex finding 3 of
    /// #151); the slot comes back when the sign-in ends without a code.
    #[test]
    fn the_last_code_slot_is_taken_once() {
        let oauth = oauth();
        oauth
            .reserved
            .store(MAX_PENDING_CODES - 1, std::sync::atomic::Ordering::SeqCst);
        let first = oauth.reserve_code();
        assert!(first.is_some());
        assert!(
            oauth.reserve_code().is_none(),
            "the table is full with the slot taken"
        );
        drop(first);
        assert!(
            oauth.reserve_code().is_some(),
            "a given-back slot is free again"
        );
    }

    /// A sign-in refused because too many codes wait must leave the user's pairing code
    /// unspent: capacity is checked before the code is consumed.
    #[test]
    fn a_full_code_table_does_not_spend_the_pairing_code() {
        let oauth = oauth();
        let auth = AuthStore::in_memory();
        let client = agent(&oauth);
        let challenge = base64::url_encode(&conn_support::hmac::sha256(b"verifier"));
        let request = authorization(&client, &challenge);
        let later = conn_support::time::now_ms() + 60_000;
        {
            let mut codes = crate::lock(&oauth.codes);
            for n in 0..MAX_PENDING_CODES {
                codes.insert(
                    format!("pending-{n}"),
                    PendingCode {
                        client_id: client.client_id.clone(),
                        client_name: client.name.clone(),
                        redirect_uri: REDIRECT.into(),
                        code_challenge: challenge.clone(),
                        resource: "http://127.0.0.1:3773/mcp".into(),
                        access: "auto".into(),
                        session_ttl_ms: auth::MCP_CLIENT_SESSION_TTL_MS,
                        expires_at_ms: later,
                    },
                );
            }
        }
        let code = auth
            .seed_pairing_for_test(auth::MCP_APPROVAL_SUBJECT_PREFIX, "auto", None, None)
            .unwrap()
            .code;
        let decision = json!({"_tag": "pairing-code", "access": "auto", "code": code});
        let Decision::PageError(message) = oauth.decide(&auth, &urls(), &request, &decision) else {
            panic!("a full table refuses the sign-in");
        };
        assert_eq!(message, TOO_MANY_SIGN_INS);
        // Once codes free up, the same pairing code still links.
        crate::lock(&oauth.codes).clear();
        assert!(matches!(
            oauth.decide(&auth, &urls(), &request, &decision),
            Decision::Redirect(_)
        ));
    }

    /// An outside agent signs in with an app approval code made with
    /// `sessionTtl: "until-revoked"`: `/oauth/mcp/token` grants the long session, and its
    /// `expires_in` says so. The session enters `/mcp` as an agent, not as a link.
    #[test]
    fn an_outside_agent_signs_in_with_an_approval_code() {
        let oauth = oauth();
        let auth = AuthStore::in_memory();
        let client = agent(&oauth);
        assert!(!client.peer_link, "a registration never marks a peer link");
        let verifier = "v".repeat(43);
        let challenge = base64::url_encode(&conn_support::hmac::sha256(verifier.as_bytes()));
        let code = auth
            .seed_pairing_for_test(
                auth::MCP_APPROVAL_SUBJECT_PREFIX,
                "auto",
                None,
                Some(auth::MAX_TTL_MS),
            )
            .unwrap()
            .code;
        let request = authorization(&client, &challenge);
        let Decision::Redirect(to) = oauth.decide(
            &auth,
            &urls(),
            &request,
            &json!({"_tag": "pairing-code", "access": "auto", "code": code}),
        ) else {
            panic!("the code approves the sign-in");
        };
        let to = url::Url::parse(&to).unwrap();
        let code = to
            .query_pairs()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.into_owned())
            .unwrap();
        let token = oauth
            .exchange(
                &auth,
                &urls(),
                &TokenRequest {
                    grant_type: Some("authorization_code".into()),
                    code: Some(code.clone()),
                    redirect_uri: request.redirect_uri.clone(),
                    client_id: Some(client.client_id.clone()),
                    code_verifier: Some(verifier.clone()),
                    resource: request.resource.clone(),
                },
                ClientInfo::default(),
            )
            .unwrap();
        assert_eq!(token["scope"], "orchestration:read orchestration:operate");
        let expires_in = token["expires_in"].as_u64().unwrap();
        assert!(
            expires_in > (auth::MAX_TTL_MS / 1000).saturating_sub(60),
            "{expires_in}"
        );
        // An outside agent's session enters `/mcp`; it is no peer link.
        assert!(
            auth.authenticate_mcp_client(token["access_token"].as_str().unwrap())
                .unwrap()
                .is_some()
        );
        let sessions = auth.client_sessions(None);
        let [session] = sessions.as_slice() else {
            panic!("one session: {sessions:?}")
        };
        assert_eq!(session.subject, auth::SUBJECT_MCP_CLIENT);
        assert_eq!(session.client.label.as_deref(), Some("Outside agent"));
        // A code is spent once.
        let again = oauth.exchange(
            &auth,
            &urls(),
            &TokenRequest {
                grant_type: Some("authorization_code".into()),
                code: Some(code),
                redirect_uri: request.redirect_uri.clone(),
                client_id: Some(client.client_id),
                code_verifier: Some(verifier),
                resource: request.resource,
            },
            ClientInfo::default(),
        );
        assert_eq!(again.unwrap_err().error, "invalid_grant");
    }

    /// Registration with the peer-link software id is refused always, with the answer a machine
    /// with Linked environments off gives, whatever else the metadata holds. An ordinary
    /// registration still works and is no peer link.
    #[test]
    fn peer_link_registration_is_refused() {
        let oauth = oauth();
        for (name, redirect_uris) in [
            (None, vec!["http://127.0.0.1/x".to_owned()]),
            (Some("Upstream · other"), vec![REDIRECT.to_owned()]),
            // A bad redirect does not change the answer.
            (Some("Upstream · other"), Vec::new()),
        ] {
            let refused = oauth
                .register(Registration {
                    client_name: name.map(str::to_owned),
                    software_id: Some(MCP_PEER_LINK_SOFTWARE_ID.into()),
                    redirect_uris: Some(redirect_uris),
                })
                .unwrap_err();
            assert_eq!(refused.error, "invalid_client_metadata");
            assert_eq!(refused.description, PEER_LINK_RETIRED_DESCRIPTION);
        }
        assert!(PEER_LINK_RETIRED_DESCRIPTION.contains("Orbit"));
        assert!(!PEER_LINK_RETIRED_DESCRIPTION.contains("Labs"));
        let ordinary = oauth
            .register(Registration {
                client_name: Some("Outside agent".into()),
                software_id: Some("some-other-software".into()),
                redirect_uris: Some(vec![REDIRECT.into()]),
            })
            .unwrap();
        assert!(!ordinary.peer_link);
        assert!(!agent(&oauth).peer_link);
    }

    /// A code an upstream carry or an old `auth.json` still holds for a peer link, and a client id
    /// registered as one, can finish no sign-in: not the `pairing-code` decision with either
    /// kind of client, and not the token exchange. Nothing is stored for the refused sign-in.
    #[test]
    fn a_historical_peer_link_code_cannot_sign_in() {
        let oauth = oauth();
        let auth = AuthStore::in_memory();
        let verifier = "v".repeat(43);
        let challenge = base64::url_encode(&conn_support::hmac::sha256(verifier.as_bytes()));
        let seed = |access: &str, ttl: Option<u64>| {
            auth.seed_pairing_for_test(auth::PEER_LINK_PAIRING_SUBJECT_PREFIX, access, None, ttl)
                .unwrap()
                .code
        };
        let peer_code = seed("auto", Some(auth::MAX_TTL_MS));
        let decide = |client: &Client, code: &str, access: &str| {
            oauth.decide(
                &auth,
                &urls(),
                &authorization(client, &challenge),
                &json!({"_tag": "pairing-code", "access": access, "code": code}),
            )
        };

        // An outside agent's client: the peer-link code is an unknown code, at its own
        // access and any other.
        let ordinary = agent(&oauth);
        for access in ["auto", "read-only", "full-access"] {
            assert!(
                matches!(
                    decide(&ordinary, &peer_code, access),
                    Decision::PageError(message) if message == McpCodeError::UnknownOrUsed.message()
                ),
                "an ordinary client signed in with a peer-link code at {access}"
            );
        }
        // A client registered as a peer link before: refused at once, for the peer-link
        // code and for an approval code, which stays unspent.
        let historical = historical_peer_client(&oauth);
        let approval = auth
            .seed_pairing_for_test(auth::MCP_APPROVAL_SUBJECT_PREFIX, "auto", None, None)
            .unwrap()
            .code;
        for code in [&peer_code, &approval] {
            assert_eq!(
                decide(&historical, code, "auto"),
                Decision::PageError(PEER_LINK_SIGN_IN_REFUSED.to_owned())
            );
        }
        assert!(
            crate::lock(&oauth.codes).is_empty(),
            "a refused sign-in left an authorization code"
        );
        assert!(
            matches!(decide(&ordinary, &approval, "auto"), Decision::Redirect(_)),
            "the refused approval code was spent"
        );
        // The token exchange: a code held for a historical peer client is dropped and signs
        // nobody in.
        crate::lock(&oauth.codes).clear();
        let sessions_before = auth.client_sessions(None).len();
        crate::lock(&oauth.codes).insert(
            "held-for-a-peer".into(),
            PendingCode {
                client_id: historical.client_id.clone(),
                client_name: historical.name.clone(),
                redirect_uri: REDIRECT.into(),
                code_challenge: challenge.clone(),
                resource: "http://127.0.0.1:3773/mcp".into(),
                access: "auto".into(),
                session_ttl_ms: auth::MCP_CLIENT_SESSION_TTL_MS,
                expires_at_ms: conn_support::time::now_ms() + 60_000,
            },
        );
        let exchange = || {
            oauth.exchange(
                &auth,
                &urls(),
                &TokenRequest {
                    grant_type: Some("authorization_code".into()),
                    code: Some("held-for-a-peer".into()),
                    redirect_uri: Some(REDIRECT.into()),
                    client_id: Some(historical.client_id.clone()),
                    code_verifier: Some(verifier.clone()),
                    resource: Some("http://127.0.0.1:3773/mcp".into()),
                },
                ClientInfo::default(),
            )
        };
        assert_eq!(exchange().unwrap_err().error, "invalid_client");
        assert!(crate::lock(&oauth.codes).is_empty(), "the code stayed held");
        assert_eq!(
            exchange().unwrap_err().error,
            "invalid_client",
            "a second try is refused too"
        );
        assert_eq!(auth.client_sessions(None).len(), sessions_before);
    }

    /// An app approval code works for its own access level only, and only with the scopes
    /// that level needs.
    #[test]
    fn an_approval_code_is_bound_to_its_access_level() {
        let auth = AuthStore::in_memory();
        let seed = |access: &str| {
            auth.seed_pairing_for_test(auth::MCP_APPROVAL_SUBJECT_PREFIX, access, None, None)
                .unwrap()
                .code
        };
        let code = seed("read-only");
        assert_eq!(
            auth.consume_mcp_code(&code, "full-access"),
            Err(McpCodeError::InsufficientScope),
            "a read-only code lacks a broader access's scopes, named first as in upstream"
        );
        let auto = seed("auto");
        assert_eq!(
            auth.consume_mcp_code(&auto, "approval-required"),
            Err(McpCodeError::UnknownOrUsed),
            "a code for auto refuses another level with the same scopes"
        );
        assert_eq!(
            auth.consume_mcp_code(&code, "read-only")
                .map(|grant| grant.access),
            Ok("read-only".into())
        );
        assert_eq!(
            auth.consume_mcp_code(&code, "read-only"),
            Err(McpCodeError::UnknownOrUsed),
            "a code is spent once"
        );
    }

    #[test]
    fn rejects_unknown_clients_and_bad_redirects() {
        let oauth = oauth();
        let auth = AuthStore::in_memory();
        let request = AuthorizationRequest {
            client_id: Some("forged.id".into()),
            ..AuthorizationRequest::default()
        };
        assert!(matches!(
            oauth.decide(&auth, &urls(), &request, &json!({"_tag": "deny"})),
            Decision::PageError(_)
        ));
        assert!(redirect_matches(
            "http://127.0.0.1:9/cb",
            "http://127.0.0.1:7/cb"
        ));
        assert!(!redirect_matches(
            "https://a.test/cb",
            "https://a.test/other"
        ));
        assert!(parse_redirect("http://example.test/cb").is_none());
        assert_eq!(take_utf16("ab🙂c", 3), "ab");
    }
}
