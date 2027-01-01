//! NATS authentication (Orbit's ADR 0271 auth callout, with per-node nkeys instead of the
//! WireGuard address). `nats-server` admits only the Hub's own nkey user directly and hands
//! every other connection to the Hub's auth callout. A node signs the server's nonce with
//! its nkey and receives a user JWT scoped to that node's subjects for about an hour.
//!
//! The key says which node a client is, and the client says as whom of the node it comes: as its identity, or as the name an
//! agent from before the identities has ([`crate::db::node_wire`]). [`admit`] lets in only the one that counts now, and the
//! JWT is for that alone. The first client that comes as the identity ends what the name had, before it gets anything.
//!
//! WebSocket clients present a peer-bound grant from `POST /api/v1/realtime/auth` and may only
//! subscribe to fleet events and, for a profile grant, their profile's events. Replay grants also
//! permit pulls through a Hub subject and replies in the grant's private inbox.
//!
//! Ported from Orbit's `NatsCredentials.php` (nkeys, JWTs in `nsc`'s format) and
//! `NodeBusAccess.php` (the callout's answer and a node's permissions).

use std::net::IpAddr;

use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use futures::StreamExt as _;
use hmac::{Hmac, Mac};
use nkeys::{KeyPair, KeyPairType};
use orbit_proto::{stream, subject};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::db::node_wire::{Phase as WirePhase, Wire};
use crate::node_id::NodeId;
use crate::{AppState, access, db, db::nats_user::Phase, node_wire};

/// The account the Hub and every node user join: the one that holds the streams.
pub const ACCOUNT: &str = orbit_proto::nats::ACCOUNT;

/// The subject `nats-server` sends authorization requests on.
const AUTH_SUBJECT: &str = "$SYS.REQ.USER.AUTH";
const SERVER_REQUEST: &str = orbit_proto::nats::SERVER_REQUEST;

/// How long a node's user JWT lasts, give or take [`LIFETIME_JITTER_SECS`]. The server then disconnects it and its
/// reconnect asks the callout again, so a removed node or a rotated key loses the bus within this time.
pub const LIFETIME_SECS: i64 = 3600;

/// The most a node's user JWT lasts longer or shorter than [`LIFETIME_SECS`]. A broker restart makes every node
/// authenticate at once; without the spread they would all expire and reconnect together every hour after it.
const LIFETIME_JITTER_SECS: i64 = 5 * 60;

const REALTIME_GRANT_SECS: i64 = 15 * 60;

/// The Hub's NATS keys, all derived from `ORBIT_NATS_SEED`: the callout issuer (an account
/// key), the Hub's own user and the one it replaces, the realtime grant signing key and the Remote Control connect
/// token signing key ([`crate::remote_control`]). The stored [`Phase`] decides which user connects and which ones the
/// broker admits.
pub struct Keys {
    issuer: KeyPair,
    hub: KeyPair,
    former: KeyPair,
    phase: Phase,
    realtime_grant: [u8; 32],
    pub(crate) remote_control: ed25519_dalek::SigningKey,
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keys")
            .field("issuer", &self.issuer.public_key())
            .field("hub", &self.hub.public_key())
            .field("gateway", &self.former.public_key())
            .field("phase", &self.phase)
            .finish()
    }
}

impl Keys {
    /// The keys from `ORBIT_NATS_SEED`: `base64:` and 32 random bytes, made like `APP_KEY`. They start in
    /// [`Phase::Legacy`]; [`Self::in_phase`] sets the stored one.
    pub fn from_seed(seed: &str) -> anyhow::Result<Self> {
        let raw = seed
            .strip_prefix("base64:")
            .and_then(|b| STANDARD.decode(b).ok())
            .filter(|b| b.len() == 32)
            .ok_or_else(|| anyhow::anyhow!("ORBIT_NATS_SEED must be base64: and 32 bytes"))?;
        let derive = |label: &str| mac(&raw, label.as_bytes()).finalize().into_bytes().into();
        let nkey = |label, kind| {
            KeyPair::new_from_raw(kind, derive(label))
                .map_err(|e| anyhow::anyhow!("derive a NATS key: {e}"))
        };
        Ok(Self {
            issuer: nkey("orbit-nats-account:issuer", KeyPairType::Account)?,
            hub: nkey("orbit-nats-user:hub", KeyPairType::User)?,
            former: nkey("orbit-nats-user:gateway", KeyPairType::User)?,
            phase: Phase::Legacy,
            realtime_grant: derive("orbit-nats-realtime:grant:v1"),
            remote_control: ed25519_dalek::SigningKey::from_bytes(&derive(
                crate::remote_control::KEY_LABEL,
            )),
        })
    }

    /// The same keys at `phase` of the user's rotation ([`db::nats_user`]).
    #[must_use]
    pub fn in_phase(self, phase: Phase) -> Self {
        Self { phase, ..self }
    }

    /// The nkey seed of the user the Hub connects as.
    pub fn connect_seed(&self) -> String {
        let user = if self.phase.connects_as_hub() {
            &self.hub
        } else {
            &self.former
        };
        user.seed().expect("a derived key has its seed")
    }

    /// The public keys a broker's authorization names.
    pub fn authorization(&self) -> orbit_proto::nats::Authorization {
        self.authorization_in(self.phase)
    }

    /// The public keys a broker's authorization names at `phase`. The running Hub keeps the phase it started with, so
    /// a broker it configures takes the stored one. `hub` is always the Hub's user; `gateway` names the former one
    /// only while a rotation admits both.
    pub fn authorization_in(&self, phase: Phase) -> orbit_proto::nats::Authorization {
        let (hub, former) = if phase.admits_hub() {
            (&self.hub, phase.admits_legacy().then_some(&self.former))
        } else {
            (&self.former, None)
        };
        orbit_proto::nats::Authorization {
            issuer: self.issuer.public_key(),
            hub: Some(hub.public_key()),
            former: former.map(KeyPair::public_key),
        }
    }

    /// The public key of the former user, `orbit-nats-user:gateway`.
    pub fn legacy_user(&self) -> String {
        self.former.public_key()
    }

    /// The authorization part of `nats.conf`: public keys only ([`orbit_proto::nats::authorization`]).
    pub fn server_config(&self) -> String {
        orbit_proto::nats::authorization(&self.authorization())
    }
}

fn mac(key: &[u8], message: &[u8]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(message);
    mac
}

#[derive(Serialize, Deserialize)]
struct RealtimeGrant {
    /// The node's identity.
    node: String,
    peer: IpAddr,
    prefix: String,
    expires_at: i64,
    id: uuid::Uuid,
    profile: Option<i64>,
    #[serde(default)]
    replay: bool,
}

impl Keys {
    /// Mints an events grant for the caller's peer and optional profile, with a Unix expiry in seconds.
    pub fn mint_realtime_grant(
        &self,
        node: NodeId,
        peer: IpAddr,
        prefix: &str,
        now: i64,
        profile: Option<i64>,
        replay: Option<uuid::Uuid>,
    ) -> (String, i64) {
        let expires_at = now + REALTIME_GRANT_SECS;
        let grant = RealtimeGrant {
            node: node.to_string(),
            peer: peer.to_canonical(),
            prefix: prefix.to_owned(),
            expires_at,
            id: replay.unwrap_or_else(uuid::Uuid::new_v4),
            profile,
            replay: replay.is_some(),
        };
        let body = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&grant).expect("realtime grant claims serialize"));
        let signature = mac(&self.realtime_grant, body.as_bytes()).finalize();
        (
            format!("{body}.{}", URL_SAFE_NO_PAD.encode(signature.into_bytes())),
            expires_at,
        )
    }

    fn verify_realtime_grant(
        &self,
        token: &str,
        peer: Option<IpAddr>,
        prefix: &str,
        now: i64,
    ) -> Option<RealtimeGrant> {
        let (body, signature) = token.split_once('.')?;
        let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
        mac(&self.realtime_grant, body.as_bytes())
            .verify_slice(&signature)
            .ok()?;
        let body = URL_SAFE_NO_PAD.decode(body).ok()?;
        let grant: RealtimeGrant = serde_json::from_slice(&body).ok()?;
        (peer == Some(grant.peer) && prefix == grant.prefix && now < grant.expires_at)
            .then_some(grant)
    }
}

/// A new nkey user for a node: (public key, seed). The Hub keeps only the public key.
pub fn issue_node_key() -> (String, String) {
    let key = KeyPair::new_user();
    (
        key.public_key(),
        key.seed().expect("a new key has its seed"),
    )
}

/// What the agent that is `node` on NATS may publish and subscribe to: pull, acknowledge (and send progress for) its
/// own orders, publish its own receipts and observations, put its own presence and state keys
/// ([`orbit_proto::kv`]), receive replies on its own inbox and the Hub's calls on its own `.rpc` subject, write objects into its own out-bucket and ask the Hub's object relay for its own in-bucket's objects
/// ([`orbit_proto::object`]). A node can ask the Hub to confirm its firewall ([`orbit_proto::firewall::confirm`]) and request its Instances' AI Router credentials and its own AI router access, and receive committed access updates.
/// Nothing else: no other node's orders or objects, no order publish, no stream changes, and
/// no JetStream read API on any bucket, as the server sends a read's answer to whatever reply subject a request names.
pub fn node_permissions(prefix: &str, node: &str, websocket: bool) -> (Vec<String>, Vec<String>) {
    let orders = stream::orders(prefix);
    let consumer = stream::node_consumer(node);
    let mut publish = vec![
        format!("$JS.API.CONSUMER.INFO.{orders}.{consumer}"),
        format!("$JS.API.CONSUMER.MSG.NEXT.{orders}.{consumer}"),
        format!("$JS.ACK.{orders}.{consumer}.>"),
        subject::receipts(prefix, node),
        orbit_proto::kv::presence_subject(prefix, node),
        orbit_proto::kv::node_state_subject(prefix, node),
        subject::progress(prefix, node),
        subject::schedule_runs(prefix, node),
        orbit_proto::process_states::subject(prefix, node),
        subject::power(prefix, node),
        orbit_proto::conn::observation_subject(prefix, node),
        orbit_proto::conn::inventory_subject(prefix, node),
        orbit_proto::instance_inventory::subject(prefix, node),
        orbit_proto::firewall::confirm::subject(prefix, node),
        orbit_proto::database_servers::subject(prefix, node),
        orbit_proto::managed::subject(prefix, node),
        subject::log_stream(prefix, node, ">"),
    ];
    publish.push(format!(
        "$O.{}.>",
        orbit_proto::object::out_bucket(prefix, node)
    ));
    publish.push(subject::object_read(prefix, node));
    publish.push(orbit_proto::egress::request(prefix, node));
    publish.push(orbit_ai_forwarder::credential_subject(prefix, node));
    publish.push(orbit_ai_forwarder::activation_subject(prefix, node));
    publish.push(orbit_ai_forwarder::access_subject(prefix, node));
    let mut subscribe = vec![
        format!("{}.>", subject::inbox(node)),
        subject::rpc(prefix, node),
        orbit_proto::managed::changed_subject(prefix, node),
        orbit_proto::conn::inventory_changed(prefix),
        orbit_proto::egress::updates(prefix, node),
        orbit_ai_forwarder::activation_changed(prefix),
        orbit_ai_forwarder::access_updates(prefix, node),
        orbit_ai_forwarder::access_changed(prefix),
    ];
    if websocket {
        publish.push(orbit_proto::websocket_apps::snapshot_subject(prefix, node));
        subscribe.push(orbit_proto::websocket_apps::subject(prefix, ">"));
    }
    (publish, subscribe)
}

/// How a node answers the Hub's calls on its `.rpc` subject ([`orbit_proto::rpc`]): one message to the reply subject
/// of each request it received, within the longest Hub RPC budget. Publishing to `_INBOX.>` would let a node
/// answer another node's requests or flood the Hub's inbox.
const NODE_RESPONSES: (u32, i64) = (
    1,
    crate::operations::DATABASE_READ_TIMEOUT.as_nanos() as i64,
);

/// Who a connection proved to be.
#[derive(Debug, PartialEq)]
enum Admitted {
    Node(Agent),
    Realtime {
        node: String,
        expires_at: i64,
        profile: Option<i64>,
        replay: Option<uuid::Uuid>,
    },
}

/// An agent as the callout lets it in.
#[derive(Debug, Clone, PartialEq)]
struct Agent {
    /// Who it is on NATS. Its JWT is for nobody else.
    token: String,
    /// The token is its node's name, for which it may get the node's identity.
    named: bool,
    websocket: bool,
}

/// The parts of an authorization request the callout reads.
struct Request {
    /// The key the server made for this connection; the answer is about it.
    user_nkey: String,
    server: String,
    /// The nkey the client claims, its signature of the nonce, and the nonce.
    nkey: Option<String>,
    sig: Option<String>,
    nonce: Option<String>,
    /// `Client` over plain NATS is the only connection a node makes.
    plain_client: bool,
    /// `Client` over WebSocket, which only an API client may use.
    websocket_client: bool,
    /// The remote peer address supplied by the NATS server.
    peer: Option<IpAddr>,
    /// The grant a WebSocket client sends.
    token: Option<String>,
    /// What the client calls itself. An agent says there as whom it comes.
    name: Option<String>,
}

/// The claims of a JWT, unverified: only `nats-server` publishes on the request subject.
pub fn claims(jwt: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(jwt).ok()?;
    let mut parts = text.split('.');
    let (_, body, _) = (parts.next()?, parts.next()?, parts.next()?);
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).ok()?).ok()
}

fn request(jwt: &[u8]) -> Option<Request> {
    let claims = claims(jwt)?;
    let nats = &claims["nats"];
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let client = &nats["client_info"];
    let opts = &nats["connect_opts"];
    Some(Request {
        user_nkey: text(&nats["user_nkey"])?,
        server: text(&nats["server_id"]["id"])?,
        nkey: text(&opts["nkey"]),
        sig: text(&opts["sig"]),
        nonce: text(&client["nonce"]),
        plain_client: client["kind"] == "Client" && client["type"] == "nats",
        websocket_client: client["kind"] == "Client" && client["type"] == "websocket",
        peer: client["host"]
            .as_str()
            .and_then(crate::access::canonical_address),
        token: text(&opts["auth_token"]),
        name: text(&opts["name"]),
    })
}

/// Whether `sig` is `nkey`'s signature of `nonce`, as a client sends it (base64url).
fn signed(nkey: &str, sig: &str, nonce: &str) -> bool {
    let Ok(key) = KeyPair::from_public_key(nkey) else {
        return false;
    };
    let Ok(sig) = URL_SAFE_NO_PAD
        .decode(sig.trim_end_matches('='))
        .or_else(|_| STANDARD.decode(sig))
    else {
        return false;
    };
    key.key_pair_type() == KeyPairType::User && key.verify(nonce.as_bytes(), &sig).is_ok()
}

/// How long the next node's user JWT lasts, in seconds: evenly random within [`LIFETIME_JITTER_SECS`] of
/// [`LIFETIME_SECS`].
fn node_lifetime() -> i64 {
    let random = getrandom::u32().expect("the OS provides randomness");
    LIFETIME_SECS - LIFETIME_JITTER_SECS + i64::from(random) % (2 * LIFETIME_JITTER_SECS + 1)
}

fn base64url_json(value: &Value) -> String {
    URL_SAFE_NO_PAD.encode(value.to_string())
}

/// A JWT in `nsc`'s format (`ed25519-nkey`, claims version 2), signed by `issuer`.
fn jwt(issuer: &KeyPair, mut claims: Value) -> String {
    claims["iss"] = json!(issuer.public_key());
    claims["jti"] = json!("");
    let digest = Sha256::digest(claims.to_string().as_bytes());
    claims["jti"] = json!(data_encoding::BASE32_NOPAD.encode(&digest));
    let signing = format!(
        "{}.{}",
        base64url_json(&json!({"typ": "JWT", "alg": "ed25519-nkey"})),
        base64url_json(&claims)
    );
    let sig = issuer
        .sign(signing.as_bytes())
        .expect("an issuer made from a seed signs");
    format!("{signing}.{}", URL_SAFE_NO_PAD.encode(sig))
}

impl Keys {
    /// A user JWT for the connection `user_nkey` in [`ACCOUNT`] with the permissions of who it proved to be. A node's
    /// lasts `node_lifetime` seconds; a realtime one ends with its grant.
    fn user_jwt(
        &self,
        user_nkey: &str,
        prefix: &str,
        who: &Admitted,
        now: i64,
        node_lifetime: i64,
    ) -> String {
        let (name, (publish, subscribe), responses, expires_at) = match who {
            Admitted::Node(agent) => {
                let (mut publish, subscribe) =
                    node_permissions(prefix, &agent.token, agent.websocket);
                if agent.named {
                    publish.push(orbit_proto::identity::subject(prefix, &agent.token));
                }
                (
                    node_user(&agent.token),
                    (publish, subscribe),
                    Some(NODE_RESPONSES),
                    now + node_lifetime,
                )
            }
            Admitted::Realtime {
                node,
                expires_at,
                profile,
                replay,
            } => {
                use crate::realtime::replay;

                let mut publish = Vec::new();
                let mut subscribe = vec![subject::events_all(prefix)];
                if let Some(profile) = profile {
                    subscribe.push(subject::profile_events(prefix, *profile, ">"));
                    if let Some(id) = replay {
                        publish.push(replay::pull_subject(prefix, *id));
                        subscribe
                            .push(format!("{}.>", subject::inbox(&replay::consumer_name(*id))));
                    }
                }
                (realtime_user(node), (publish, subscribe), None, *expires_at)
            }
        };
        // An empty allow list allows everything, so a user that publishes nothing is denied every subject.
        let publish = if publish.is_empty() {
            json!({"deny": [">"]})
        } else {
            json!({"allow": publish})
        };
        let mut nats = json!({
            "type": "user", "version": 2,
            "pub": publish, "sub": {"allow": subscribe},
            "subs": -1, "data": -1, "payload": -1,
        });
        if let Some((max, ttl)) = responses {
            nats["resp"] = json!({"max": max, "ttl": ttl});
        }
        jwt(
            &self.issuer,
            json!({
                "iat": now, "exp": expires_at, "name": name,
                "sub": user_nkey, "aud": ACCOUNT, "nats": nats,
            }),
        )
    }

    /// Tests: simulates `nats-server` asking the Hub's auth callout to authorize a node
    /// connecting with `seed` against the live SQLite database (`db::node_by_nats_key`), returning
    /// the decoded authorization response claims.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub async fn test_authorize_seed(&self, prefix: &str, seed: &str) -> Value {
        let node = KeyPair::from_seed(seed).expect("valid node nkey seed");
        let server = KeyPair::new_server();
        let nonce = "test-nonce";
        let sig = URL_SAFE_NO_PAD.encode(node.sign(nonce.as_bytes()).expect("sign nonce"));
        let req = jwt(
            &server,
            json!({"nats": {
                "server_id": {"name": "s", "host": "h", "id": "NSERVER"},
                "user_nkey": "UCONNECTION",
                "client_info": {"host": "10.0.0.2", "id": 7, "kind": "Client", "type": "nats", "nonce": nonce},
                "connect_opts": {
                    "protocol": 1,
                    "nkey": node.public_key(),
                    "sig": sig,
                },
            }}),
        );
        let response = authorize(
            self,
            prefix,
            &request(req.as_bytes()).expect("readable auth request"),
            chrono::Utc::now().timestamp(),
            node_lifetime(),
            async |key, _| {
                let wire = db::node_wire::of_key(&key).await.ok().flatten();
                let token = wire.as_ref().and_then(|wire| wire.token());
                Ok(Agent {
                    token: token.ok_or(UNKNOWN)?,
                    named: wire.is_some_and(|wire| wire.legacy.is_some()),
                    websocket: false,
                })
            },
            async |_| false,
        )
        .await;
        claims(response.as_bytes()).expect("response jwt claims")
    }

    /// The signed answer to server `server` about `user_nkey`: a user JWT or a refusal.
    fn response(
        &self,
        user_nkey: &str,
        server: &str,
        now: i64,
        answer: Result<String, &str>,
    ) -> String {
        let mut nats = json!({"type": "authorization_response", "version": 2});
        match answer {
            Ok(user) => nats["jwt"] = json!(user),
            Err(error) => nats["error"] = json!(error),
        }
        jwt(
            &self.issuer,
            json!({"iat": now, "sub": user_nkey, "aud": server, "nats": nats}),
        )
    }
}

/// The refusal of a key the Hub issued to no node.
const UNKNOWN: &str = "nats.node_unknown";
/// The refusal of a client that comes as somebody its node is not now.
const IDENTITY_REFUSED: &str = "nats.identity_refused";
/// The refusal of an agent that comes as its node's identity while something of the name it had may be left. It tries again.
const IDENTITY_PENDING: &str = "nats.identity_pending";

/// Proves the realtime grant for a WebSocket or the node's nkey for a standard NATS connection. `agent_for` answers whom of
/// the node with that key the client with that name is.
async fn identify(
    req: &Request,
    keys: &Keys,
    prefix: &str,
    now: i64,
    agent_for: impl AsyncFnOnce(String, &str) -> Result<Agent, &'static str>,
    realtime_allowed: impl AsyncFnOnce(&RealtimeGrant) -> bool,
) -> Result<Admitted, &'static str> {
    if req.websocket_client {
        let token = req.token.as_deref().ok_or("nats.grant_required")?;
        let grant = keys
            .verify_realtime_grant(token, req.peer, prefix, now)
            .ok_or("nats.grant_invalid")?;
        if !realtime_allowed(&grant).await {
            return Err("nats.grant_invalid");
        }
        return Ok(Admitted::Realtime {
            node: grant.node,
            expires_at: grant.expires_at,
            profile: grant.profile,
            replay: grant.replay.then_some(grant.id),
        });
    }
    if !req.plain_client || req.token.is_some() {
        return Err("nats.connection_refused");
    }
    let (Some(nkey), Some(sig), Some(nonce)) = (&req.nkey, &req.sig, &req.nonce) else {
        return Err("nats.credentials_required");
    };
    if !signed(nkey, sig, nonce) {
        return Err("nats.signature_invalid");
    }
    let name = req.name.as_deref().unwrap_or_default();
    agent_for(nkey.clone(), name).await.map(Admitted::Node)
}

/// Whether the client called `name` is a connection of the agent that is `token`, and if so whether it is the main one.
fn comes_as(token: &str, name: &str) -> Option<bool> {
    use orbit_proto::identity::{PURPOSES, side_client};

    if crate::presence::is_main_agent_connection(token, name) {
        return Some(true);
    }
    PURPOSES
        .iter()
        .any(|purpose| side_client(token, purpose) == name)
        .then_some(false)
}

/// Lets the client called `name` in, which holds the key `nats_key`, as whom of its node it comes: only as the token the node
/// has now, or as its identity in place of its name, once nothing is left of that ([`node_wire::cut_over`]). Answers with the
/// node's admission. The caller keeps it until the broker got the answer: whoever ends sessions of the node after that finds
/// this one.
async fn admit(
    state: &AppState,
    nats_key: &str,
    name: &str,
) -> Result<(Agent, tokio::sync::OwnedMutexGuard<()>), &'static str> {
    let of_key = async || match db::node_wire::of_key(nats_key).await {
        Ok(found) => found.ok_or(UNKNOWN),
        Err(err) => {
            tracing::error!(%err, "look up a NATS key");
            Err(UNKNOWN)
        }
    };
    let admission = state.wires.admission(of_key().await?.id).await;
    // Once more, as nobody else moves the node or gives it another key now.
    let wire = of_key().await?;
    let id = wire.id.to_string();
    let token = if comes_as(&id, name).is_some() {
        if let Some(legacy) = &wire.legacy {
            node_wire::cut_over(state, &wire, legacy)
                .await
                .map_err(|error| {
                    tracing::warn!(node = %wire.name, error = %format!("{error:#}"), "the node's former name is not cleared yet");
                    IDENTITY_PENDING
                })?;
        }
        id
    } else {
        let legacy = wire.legacy.as_ref().ok_or(IDENTITY_REFUSED)?;
        let unnamed = orbit_proto::identity::UNNAMED_CLIENTS.contains(&name);
        let main = comes_as(legacy, name).or(unnamed.then_some(false));
        let main = main.ok_or(IDENTITY_REFUSED)?;
        match wire.phase {
            Some(WirePhase::CuttingOver) => return Err(IDENTITY_REFUSED),
            // The agent starts again without its identity. Its other connections say nothing about that.
            Some(WirePhase::Migrating) if main => {
                db::node_wire::abandon_migration(wire.id)
                    .await
                    .map_err(|err| {
                        tracing::error!(%err, "take back a node's move to its identity");
                        IDENTITY_PENDING
                    })?;
            }
            _ => {}
        }
        legacy.clone()
    };
    let websocket = crate::db::websockets::authorized(&wire.name)
        .await
        .unwrap_or_else(|err| {
            tracing::error!(%err, "look up a websocket role");
            false
        });
    let agent = Agent {
        named: wire.legacy.as_ref() == Some(&token),
        token,
        websocket,
    };
    Ok((agent, admission))
}

/// The callout's signed answer to a parsed authorization request. An admitted node's user JWT lasts `node_lifetime`
/// seconds from `now`.
async fn authorize(
    keys: &Keys,
    prefix: &str,
    req: &Request,
    now: i64,
    node_lifetime: i64,
    agent_for: impl AsyncFnOnce(String, &str) -> Result<Agent, &'static str>,
    realtime_allowed: impl AsyncFnOnce(&RealtimeGrant) -> bool,
) -> String {
    let answer = match identify(req, keys, prefix, now, agent_for, realtime_allowed).await {
        Ok(who) => {
            tracing::debug!(?who, "NATS connection admitted");
            Ok(keys.user_jwt(&req.user_nkey, prefix, &who, now, node_lifetime))
        }
        Err(error) => {
            tracing::warn!(error, "NATS connection refused");
            Err(error)
        }
    };
    keys.response(&req.user_nkey, &req.server, now, answer)
}

async fn realtime_allowed(state: &AppState, grant: &RealtimeGrant) -> crate::api::ApiResult<bool> {
    // A grant from before the identities names none.
    let Ok(id) = grant.node.parse::<NodeId>() else {
        return Ok(false);
    };
    let Some(node) = db::node_ids::name(id).await? else {
        return Ok(false);
    };
    let node = node.as_str();
    if state
        .locks
        .held(&crate::locks::Locks::node_access_key(node))
        || db::node_removal::claimed(node).await?
        || !access::caller(grant.peer)
            .await?
            .is_some_and(|caller| caller.node_id == id)
        // realtime:auth uses the same Hub authority rule through Scope::Gateway.
        || !access::has_hub_authority(state, node).await?
    {
        return Ok(false);
    }
    match grant.profile {
        Some(profile) => Ok(crate::extensions::realtime_profile(node).await? == Some(profile)),
        None => Ok(true),
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_realtime_grant(
    state: &AppState,
    token: &str,
    peer: IpAddr,
    node: NodeId,
    expires_at: i64,
) -> bool {
    let request = Request {
        user_nkey: "UCONNECTION".into(),
        server: "NSERVER".into(),
        nkey: None,
        sig: None,
        nonce: None,
        plain_client: false,
        websocket_client: true,
        peer: Some(peer),
        token: Some(token.to_owned()),
        name: None,
    };
    identify(
        &request,
        &state.nats_keys,
        &state.subject_prefix,
        chrono::Utc::now().timestamp(),
        async |_, _| Err(UNKNOWN),
        async |grant| {
            realtime_allowed(state, grant)
                .await
                .expect("load the realtime grant for the test peer")
        },
    )
    .await
        == Ok(Admitted::Realtime {
            node: node.to_string(),
            expires_at,
            profile: None,
            replay: None,
        })
}

const REALTIME_USER: &str = "realtime-";

fn realtime_user(node: &str) -> String {
    format!("{REALTIME_USER}{node}")
}

#[derive(Deserialize)]
struct SystemReply<T> {
    data: Option<T>,
    error: Option<SystemError>,
}

#[derive(Deserialize)]
struct SystemError {
    code: u16,
    description: String,
}

#[derive(Serialize)]
struct ConnectionQuery<'a> {
    auth: bool,
    user: &'a str,
    limit: usize,
}

#[derive(Deserialize)]
struct Connections {
    connections: Vec<Connection>,
}

#[derive(Deserialize)]
struct Connection {
    cid: u64,
}

#[derive(Serialize)]
struct Kick {
    cid: u64,
}

async fn system_request<T: serde::de::DeserializeOwned>(
    client: &async_nats::Client,
    subject: String,
    request: &impl Serialize,
) -> anyhow::Result<SystemReply<T>> {
    let payload = serde_json::to_vec(request)?;
    let response = client.request(subject, payload.into()).await?;
    Ok(serde_json::from_slice(&response.payload)?)
}

async fn claim_realtime_admission(state: &AppState) -> crate::locks::Claim {
    state
        .locks
        .claim(
            [crate::locks::Key::new(
                crate::locks::ResourceKind::RealtimeAdmission,
                "",
            )],
            None,
        )
        .await
        .expect("an untimed realtime claim waits until free")
}

/// The NATS users a revocation disconnects: always the node's realtime (Conn) connections, and for an identity change
/// or removal also its agent connections, whose JWTs would otherwise live out their lifetime.
fn revoked_users(wire: &Wire, change: access::Revocation<'_>) -> Vec<String> {
    if matches!(change, access::Revocation::Grant { .. }) {
        return realtime_users(wire).into();
    }
    users(wire)
}

/// Every NATS user of the node.
fn users(wire: &Wire) -> Vec<String> {
    let agents = wire.ever();
    let agents = agents.iter().map(|token| node_user(token));
    realtime_users(wire).into_iter().chain(agents).collect()
}

/// The realtime users of the node: its identity, and its name, under which a Hub from before the identities let it in.
fn realtime_users(wire: &Wire) -> [String; 2] {
    [&wire.id.to_string(), &wire.name].map(|node| realtime_user(node))
}

fn node_user(node: &str) -> String {
    format!("node-{node}")
}

/// Ends every NATS connection of the node that is or was `wire`, its agent's and its realtime ones, after its NATS key was
/// rotated or it was removed. The auth callout already refuses the old key, so a kicked connection cannot come back with it.
pub async fn disconnect_node(state: &AppState, wire: &Wire) -> anyhow::Result<()> {
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        disconnect(state, wire.id, &users(wire)),
    )
    .await
    .map_err(|_| anyhow::anyhow!("NATS disconnect timed out"))?
}

async fn disconnect(state: &AppState, node: NodeId, users: &[String]) -> anyhow::Result<()> {
    // Let in-flight auth replies reach the server before asking for its connections. New
    // replies for this node are denied by the node access claim held by the caller.
    drop(claim_realtime_admission(state).await);
    drop(state.wires.admission(node).await);
    let mut errors = Vec::new();
    let former = former_realtime_users(state).await.unwrap_or_else(|error| {
        errors.push(format!("connections from before the identities: {error}"));
        Vec::new()
    });
    let mut ended = std::collections::BTreeSet::new();
    for user in users.iter().chain(&former) {
        match disconnect_user(state, user, KICK_PAGE).await {
            Ok(kicked) => ended.extend(kicked),
            Err(error) => errors.push(format!("{user}: {error}")),
        }
    }
    anyhow::ensure!(errors.is_empty(), "{}", errors.join("; "));
    // Nobody gets anything more once this answers. The node itself may be back by now, with new credentials.
    for _ in 0..ENDED_LOOKS {
        let left = crate::presence::fetch_connz(&state.nats, KICK_PAGE).await?;
        if !left.iter().any(|(id, ..)| ended.contains(&id.cid)) {
            return Ok(());
        }
        tokio::time::sleep(ENDED_LOOK).await;
    }
    anyhow::bail!("the broker still has a connection that it was told to end")
}

/// The users with a realtime connection who are no node's identity: an earlier Hub let them in under a node's name, which may be
/// another node's by now, or look like an identity. The broker keeps them through the Hub's upgrade until their JWT ends
/// ([`REALTIME_GRANT_SECS`]), and nothing says whose they are, so every revocation ends all of them. An app asks for a new grant then,
/// and one that may not have it stays out.
async fn former_realtime_users(state: &AppState) -> anyhow::Result<Vec<String>> {
    let nodes = db::node_wire::all().await;
    let nodes = nodes.map_err(|error| anyhow::anyhow!("{error}"))?;
    let present: std::collections::BTreeSet<_> = nodes
        .values()
        .map(|wire| realtime_user(&wire.id.to_string()))
        .collect();
    let connections = crate::presence::fetch_connz(&state.nats, KICK_PAGE).await?;
    let users: std::collections::BTreeSet<_> = connections
        .into_iter()
        .map(|(_, user, _, _)| user)
        .filter(|user| user.starts_with(REALTIME_USER) && !present.contains(user))
        .collect();
    Ok(users.into_iter().collect())
}

/// Ends every connection of the agent that is `token`, and waits until the broker has none. The caller holds the node's
/// admission, so no other comes.
///
/// # Errors
/// The broker did not say that none is left.
pub(crate) async fn end_sessions(state: &AppState, token: &str) -> anyhow::Result<()> {
    let user = node_user(token);
    disconnect_user(state, &user, KICK_PAGE).await?;
    // A kicked connection may take a moment to go.
    for _ in 0..ENDED_LOOKS {
        if connections_of(state, &user, 1).await?.is_empty() {
            return Ok(());
        }
        tokio::time::sleep(ENDED_LOOK).await;
    }
    anyhow::bail!("the broker still has a connection of {user}")
}

/// How often, and how far apart, [`end_sessions`] looks whether the broker has a connection left.
const ENDED_LOOKS: u32 = 50;
const ENDED_LOOK: std::time::Duration = std::time::Duration::from_millis(100);

/// The IDs of up to `limit` connections of `username`, in whichever account.
async fn connections_of(
    state: &AppState,
    username: &str,
    limit: usize,
) -> anyhow::Result<Vec<u64>> {
    let server = state.nats.server_info().server_id;
    anyhow::ensure!(!server.is_empty(), "NATS server is not connected");
    let query = ConnectionQuery {
        auth: true,
        user: username,
        limit,
    };
    let subject = format!("{SERVER_REQUEST}.{server}.CONNZ");
    let response = system_request::<Connections>(&state.nats, subject, &query).await?;
    let data = response.data.context("NATS CONNZ failed")?;
    Ok(data
        .connections
        .into_iter()
        .map(|connection| connection.cid)
        .collect())
}

/// How many connections one `CONNZ` request of a revocation lists.
const KICK_PAGE: usize = 128;

/// Ends every connection of `username`, whichever account it is in, listing them `page` at a time. Answers their IDs.
async fn disconnect_user(
    state: &AppState,
    username: &str,
    page: usize,
) -> anyhow::Result<Vec<u64>> {
    let server = state.nats.server_info().server_id;
    anyhow::ensure!(!server.is_empty(), "NATS server is not connected");
    let server_subject = format!("{SERVER_REQUEST}.{server}");
    kick_connections(
        page,
        |limit| connections_of(state, username, limit),
        |cid| {
            let subject = format!("{server_subject}.KICK");
            async move {
                let response = system_request::<()>(&state.nats, subject, &Kick { cid }).await?;
                // A client may close on its own between CONNZ and KICK.
                if let Some(error) = response.error {
                    anyhow::ensure!(
                        error.description == "no such client or leafnode id",
                        "NATS KICK failed ({})",
                        error.code
                    );
                }
                Ok(())
            }
        },
    )
    .await
}

async fn kick_connections<List, KickResult>(
    page: usize,
    connections: impl Fn(usize) -> List,
    kick: impl Fn(u64) -> KickResult,
) -> anyhow::Result<Vec<u64>>
where
    List: Future<Output = anyhow::Result<Vec<u64>>>,
    KickResult: Future<Output = anyhow::Result<()>>,
{
    let mut failures = std::collections::BTreeMap::new();
    let mut kicked = Vec::new();
    loop {
        // Fetch from the start each time. Connections may disappear between queries, including
        // a failed request whose kick took effect. Expand past any failures still on the list.
        let limit = page + failures.len();
        let connections = connections(limit).await?;
        let last_page = connections.len() < limit;
        let pending = connections
            .into_iter()
            .filter(|cid| !failures.contains_key(cid));
        let results = futures::future::join_all(pending.map(|cid| {
            let kicked = kick(cid);
            async move { (cid, kicked.await) }
        }))
        .await;
        for (cid, result) in results {
            match result {
                Ok(()) => kicked.push(cid),
                Err(error) => drop(failures.insert(cid, error)),
            }
        }
        if last_page {
            break;
        }
    }
    anyhow::ensure!(
        failures.is_empty(),
        "{} NATS KICK requests failed",
        failures.len()
    );
    Ok(kicked)
}

/// Ends the node's realtime connections when an access edge changes, and its agent connections too when its identity
/// changes or it is removed.
pub struct AccessRemoval;

impl access::AccessRemovalHook for AccessRemoval {
    fn removed<'a>(&'a self, _consumer: &'a str, _serving: &'a str) -> access::HookFuture<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn revoke<'a>(
        &'a self,
        state: &'a AppState,
        node: &'a str,
        change: access::Revocation<'a>,
    ) -> access::RevokeFuture<'a> {
        Box::pin(async move {
            let serving = match change {
                access::Revocation::Grant { serving } => serving,
                access::Revocation::Identity | access::Revocation::Removal { .. } => node,
            };
            let disconnected = async {
                let wire = db::node_wire::of(node).await;
                let Some(wire) = wire.map_err(|error| anyhow::anyhow!("{error}"))? else {
                    return Ok(());
                };
                disconnect(state, wire.id, &revoked_users(&wire, change)).await
            };
            let limit = std::time::Duration::from_secs(60);
            let code = match tokio::time::timeout(limit, disconnected).await {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(error)) => {
                    tracing::warn!(%node, %error, "NATS revocation failed");
                    access::RevokeFailureCode::Unreachable
                }
                Err(_) => access::RevokeFailureCode::Timeout,
            };
            Err(vec![access::RevokeFailure::new(
                access::RevokeTargetKind::Nats,
                serving,
                None,
                code,
            )])
        })
    }
}

/// Registers the callout before accepting connections that need it.
pub async fn subscribe(client: &async_nats::Client) -> anyhow::Result<async_nats::Subscriber> {
    let requests = client.subscribe(AUTH_SUBJECT).await?;
    client.flush().await?;
    Ok(requests)
}

/// Answers `nats-server`'s authorization requests until the subscription ends.
pub async fn run(state: AppState) -> anyhow::Result<()> {
    let requests = subscribe(&state.nats).await?;
    serve(state, requests).await
}

/// How many clients the callout answers at once. A node that moves to its identity takes a while, and holds up no other.
const ADMISSIONS: usize = 64;

pub async fn serve(state: AppState, requests: async_nats::Subscriber) -> anyhow::Result<()> {
    requests
        .for_each_concurrent(ADMISSIONS, |msg| answer(&state, msg))
        .await;
    anyhow::bail!("authorization subscription ended")
}

async fn answer(state: &AppState, msg: async_nats::Message) {
    let Some(reply) = msg.reply else { return };
    let Some(req) = request(&msg.payload) else {
        return;
    };
    // Both replies and revocation requests use state.nats. NATS applies an auth reply
    // before processing the CONNZ request that follows it on the same connection.
    let _realtime = if req.websocket_client {
        Some(claim_realtime_admission(state).await)
    } else {
        None
    };
    let mut admission = None;
    let mut came = None;
    let answer = authorize(
        &state.nats_keys,
        &state.subject_prefix,
        &req,
        chrono::Utc::now().timestamp(),
        node_lifetime(),
        async |key: String, name: &str| {
            let (agent, held) = admit(state, &key, name).await?;
            admission = Some(held);
            // The agent's own connection, as its node's identity: it leaves NATS later, and a name has no time left.
            if !agent.named && comes_as(&agent.token, name) == Some(true) {
                came = agent.token.parse::<NodeId>().ok();
            }
            Ok(agent)
        },
        async |grant| {
            realtime_allowed(state, grant).await.unwrap_or_else(|err| {
                tracing::error!(error = %err.text(), "look up realtime Hub access");
                false
            })
        },
    )
    .await;
    if let Err(err) = state.nats.publish(reply, answer.into()).await {
        tracing::warn!(%err, "answer an authorization request");
    }
    drop(admission);
    if let Some(node) = came {
        provide_orders(state, node);
    }
}

/// The first and the longest pause before a consumer is tried again.
const PROVIDE_AGAIN: std::time::Duration = std::time::Duration::from_millis(500);
const PROVIDE_AGAIN_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// Makes the consumer of `node`'s orders, in a task of its own: no admission waits for JetStream. An agent leaves NATS only on the
/// word of that consumer that nothing is left, also one that never got an order here. It goes on until it is there or the node is
/// gone. A Hub that ends before that leaves it to the next connection of the agent, which comes at the latest when its JWT ends.
fn provide_orders(state: &AppState, node: NodeId) {
    let Some(providing) = state.wires.provides(node) else {
        return;
    };
    let state = state.clone();
    laravel::task::spawn(async move {
        let _providing = providing;
        let token = node.to_string();
        let mut pause = PROVIDE_AGAIN;
        loop {
            let made = state.bus.provide_node(&token).await;
            match db::node_wire::of_id(node).await {
                // It was removed meanwhile, with everything it had.
                Ok(None) => {
                    if let Err(error) = state.bus.forget_node(&state.nats, &token).await {
                        tracing::warn!(%node, %error, "a removed node's orders are still on NATS");
                    }
                    return;
                }
                Ok(Some(_)) if made.is_ok() => return,
                _ => {}
            }
            if let Err(error) = made {
                tracing::warn!(%node, %error, again_in = ?pause, "the node has no order consumer yet");
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(PROVIDE_AGAIN_MAX);
        }
    });
}

#[cfg(any(test, feature = "test-fixtures"))]
pub mod tests {
    use super::*;

    #[test]
    fn identity_changes_and_removals_disconnect_the_agent_too() {
        let mut wire = Wire {
            id: NodeId::new(),
            name: "a".into(),
            legacy: None,
            phase: None,
        };
        let id = wire.id;
        for legacy in [None, Some("former")] {
            wire.legacy = legacy.map(str::to_owned);
            assert_eq!(
                revoked_users(&wire, access::Revocation::Grant { serving: "b" }),
                [format!("realtime-{id}"), "realtime-a".into()]
            );
            // Whoever it is on NATS now, and whoever it may have become meanwhile.
            let mut all = vec![format!("realtime-{id}"), "realtime-a".into()];
            all.extend(legacy.map(|legacy| format!("node-{legacy}")));
            all.push(format!("node-{id}"));
            for change in [
                access::Revocation::Identity,
                access::Revocation::Removal { offline: false },
                access::Revocation::Removal { offline: true },
            ] {
                assert_eq!(revoked_users(&wire, change), all, "{change:?}");
            }
        }
    }
    pub const SEED: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    #[test]
    fn server_config_renders_through_orbit_proto_byte_for_byte() {
        let keys = keys();
        let config = keys.server_config();
        assert_eq!(
            config.as_bytes(),
            crate::nats_config::tests::GOLDEN_AUTHORIZATION.as_bytes()
        );
        assert_eq!(
            config,
            orbit_proto::nats::authorization(&keys.authorization())
        );
        let debug = format!("{keys:?}");
        assert!(!debug.contains(&keys.connect_seed()), "{debug}");
    }

    pub fn keys() -> Keys {
        Keys::from_seed(SEED).expect("fixture seed creates NATS keys")
    }

    /// A node the test callout admits: its name, whether it has a websocket role, and the account it joins.
    #[derive(Clone)]
    struct Known {
        node: String,
        websocket: bool,
        account: String,
    }

    impl Known {
        fn agent(self) -> Agent {
            Agent {
                token: self.node,
                named: false,
                websocket: self.websocket,
            }
        }
    }

    /// The callout's signed `answer`, with the admitted user in `account`.
    fn placed(answer: &str, account: &str) -> String {
        let mut response = claims(answer.as_bytes()).expect("the callout's answer is a JWT");
        if let Some(user) = response["nats"]["jwt"].as_str() {
            let mut user = claims(user.as_bytes()).expect("the callout's user is a JWT");
            user["aud"] = json!(account);
            response["nats"]["jwt"] = json!(jwt(&keys().issuer, user));
        }
        jwt(&keys().issuer, response)
    }

    /// A `nats-server` with JetStream and the Hub's auth callout, which admits the nodes in `nodes` (public key,
    /// node). Its log is in `log`. Runs only when `ORBIT_TEST_NATS_SERVER` names a `nats-server` binary.
    pub struct Live {
        _server: tokio::process::Child,
        pub url: String,
        pub websocket_url: String,
        pub hub: async_nats::Client,
        pub log: std::path::PathBuf,
        conf: std::path::PathBuf,
        ports: std::path::PathBuf,
        known: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Known>>>,
        _dir: tempfile::TempDir,
    }

    impl Live {
        pub async fn start(nodes: &[(&str, &KeyPair)]) -> Self {
            let roles = nodes
                .iter()
                .map(|(node, key)| (*node, *key, false))
                .collect::<Vec<_>>();
            Self::with_websocket_roles(&roles).await
        }

        pub async fn start_with_authorization(
            nodes: &[(&str, &KeyPair)],
            authorization: &str,
        ) -> Self {
            let roles = nodes
                .iter()
                .map(|(node, key)| (*node, *key, false))
                .collect::<Vec<_>>();
            Self::with_websocket_roles_and_authorization(&roles, authorization).await
        }

        pub async fn with_websocket_roles(nodes: &[(&str, &KeyPair, bool)]) -> Self {
            Self::with_websocket_roles_and_authorization(nodes, &keys().server_config()).await
        }

        async fn with_websocket_roles_and_authorization(
            nodes: &[(&str, &KeyPair, bool)],
            authorization: &str,
        ) -> Self {
            let known = nodes.iter().map(|(node, key, websocket)| {
                let known = Known {
                    node: (*node).to_owned(),
                    websocket: *websocket,
                    account: ACCOUNT.to_owned(),
                };
                (key.public_key(), known)
            });
            Self::with_known(known.collect(), authorization).await
        }

        /// [`Self::start`] with each node (name, key, account) in the account it names, and the authorization it runs.
        pub async fn start_in_accounts(nodes: &[(&str, &KeyPair, &str)]) -> (Self, String) {
            let accounts = nodes
                .iter()
                .map(|(_, _, account)| *account)
                .filter(|account| *account != ACCOUNT)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .map(|account| format!("{account} {{}}\n"))
                .collect::<String>();
            let authorization = keys().server_config().replacen(
                "accounts {\n",
                &format!("accounts {{\n{accounts}"),
                1,
            );
            let known = nodes.iter().map(|(node, key, account)| {
                let known = Known {
                    node: (*node).to_owned(),
                    websocket: false,
                    account: (*account).to_owned(),
                };
                (key.public_key(), known)
            });
            let live = Self::with_known(known.collect(), &authorization).await;
            (live, authorization)
        }

        /// The callout refuses `key` from now on, as after its rotation. Its connections stay.
        pub fn forget(&self, key: &KeyPair) {
            let removed = self
                .known
                .lock()
                .expect("known nodes lock")
                .remove(&key.public_key());
            assert!(removed.is_some(), "the callout did not know this key");
        }

        async fn with_known(
            nodes: std::collections::HashMap<String, Known>,
            authorization: &str,
        ) -> Self {
            let live =
                Self::boot_with_authorization(std::net::Ipv4Addr::LOCALHOST.into(), authorization)
                    .await;
            *live.known.lock().expect("known nodes lock") = nodes;
            let known = std::sync::Arc::clone(&live.known);
            let mut requests = subscribe(&live.hub)
                .await
                .expect("subscribe the test auth callout");
            let answers = live.hub.clone();
            tokio::spawn(async move {
                while let Some(msg) = requests.next().await {
                    let Some(reply) = msg.reply else { continue };
                    let Some(req) = request(&msg.payload) else {
                        continue;
                    };
                    let now = chrono::Utc::now().timestamp();
                    let found = req
                        .nkey
                        .as_ref()
                        .and_then(|key| known.lock().expect("known nodes lock").get(key).cloned());
                    let account = found.as_ref().map(|known| known.account.clone());
                    let mut answer = authorize(
                        &keys(),
                        "alt",
                        &req,
                        now,
                        node_lifetime(),
                        async |_, _| found.map(Known::agent).ok_or(UNKNOWN),
                        async |_| true,
                    )
                    .await;
                    if let Some(account) = account.filter(|account| account != ACCOUNT) {
                        answer = placed(&answer, &account);
                    }
                    let _ = answers.publish(reply, answer.into()).await;
                }
            });
            synced(&live.hub, "$JS.API.INFO".into()).await;
            live
        }

        pub async fn boot() -> Self {
            Self::boot_on(std::net::Ipv4Addr::LOCALHOST.into()).await
        }

        pub async fn boot_on(websocket_ip: IpAddr) -> Self {
            Self::boot_with_authorization(websocket_ip, &keys().server_config()).await
        }

        async fn boot_with_authorization(websocket_ip: IpAddr, authorization: &str) -> Self {
            Self::boot_as(websocket_ip, authorization, &keys().connect_seed()).await
        }

        /// A broker under `authorization` without a callout, whose own connection signs with `seed`.
        pub async fn boot_with_user(authorization: &str, seed: &str) -> Self {
            Self::boot_as(std::net::Ipv4Addr::LOCALHOST.into(), authorization, seed).await
        }

        async fn boot_as(websocket_ip: IpAddr, authorization: &str, seed: &str) -> Self {
            let binary = std::env::var("ORBIT_TEST_NATS_SERVER")
                .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
            let dir = tempfile::tempdir().expect("create the NATS fixture directory");
            let ports = dir.path().join("ports");
            std::fs::create_dir(&ports).expect("create the NATS ports directory");
            let log = dir.path().join("nats.log");
            let quoted = |p: &std::path::Path| Value::from(p.to_string_lossy()).to_string();
            let conf = dir.path().join("nats.conf");
            let ws_addr = match websocket_ip {
                IpAddr::V4(ip) => format!("{ip}:-1"),
                IpAddr::V6(ip) => format!("[{ip}]:-1"),
            };
            std::fs::write(
                &conf,
                format!(
                    "listen: \"127.0.0.1:-1\"\nwebsocket {{ listen: \"{ws_addr}\", no_tls: true }}\nports_file_dir: {}\nlog_file: {}\njetstream {{ store_dir: {} }}\n{}",
                    quoted(&ports),
                    quoted(&log),
                    quoted(&dir.path().join("js")),
                    authorization
                ),
            )
            .expect("write the NATS fixture configuration");
            let server = tokio::process::Command::new(binary)
                .arg("-c")
                .arg(&conf)
                .kill_on_drop(true)
                .spawn()
                .expect("spawn the test NATS server");
            let addresses = crate::bus::nats_test_ports(&ports).await;
            let url = addresses["nats"][0]
                .as_str()
                .expect("the ports file lists a NATS URL")
                .to_owned();
            let websocket_url = addresses["websocket"][0]
                .as_str()
                .expect("the ports file lists a WebSocket URL")
                .to_owned();
            let mut hub = None;
            for _ in 0..50 {
                if let Ok(c) = async_nats::ConnectOptions::with_nkey(seed.to_owned())
                    .connect(&url)
                    .await
                {
                    hub = Some(c);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            let hub = hub.expect("the Hub connects to nats-server");
            Self {
                _server: server,
                url,
                websocket_url,
                hub,
                log,
                conf,
                ports,
                known: Default::default(),
                _dir: dir,
            }
        }

        /// Rewrites `nats.conf` with `authorization`, keeping the bound listeners.
        fn rewrite_conf(&self, authorization: &str) {
            let quoted = |p: &std::path::Path| Value::from(p.to_string_lossy()).to_string();
            let listen = self
                .url
                .strip_prefix("nats://")
                .expect("nats URL has nats:// scheme");
            let ws_listen = self
                .websocket_url
                .strip_prefix("ws://")
                .expect("websocket URL has ws:// scheme");
            std::fs::write(
                &self.conf,
                format!(
                    "listen: \"{listen}\"\nwebsocket {{ listen: \"{ws_listen}\", no_tls: true }}\nports_file_dir: {}\nlog_file: {}\njetstream {{ store_dir: {} }}\n{}",
                    quoted(&self.ports),
                    quoted(&self.log),
                    quoted(&self._dir.path().join("js")),
                    authorization
                ),
            )
            .expect("rewrite NATS fixture configuration");
        }

        /// Stops the broker and starts another on the same listeners and store, which has another server ID. Its clients
        /// reconnect on their own; this waits for the Hub's.
        pub async fn restart(&mut self, authorization: &str) {
            let before = self.hub.server_info().server_id;
            self.rewrite_conf(authorization);
            self._server
                .kill()
                .await
                .expect("stop the test NATS server");
            let binary = std::env::var("ORBIT_TEST_NATS_SERVER")
                .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
            self._server = tokio::process::Command::new(binary)
                .arg("-c")
                .arg(&self.conf)
                .kill_on_drop(true)
                .spawn()
                .expect("spawn the test NATS server again");
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while self.hub.server_info().server_id == before {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the Hub reconnects to the restarted nats-server");
        }

        /// Rewrites `nats.conf` with `authorization` (keeping the bound listeners) and sends SIGHUP.
        pub fn reload_authorization(&self, authorization: &str) {
            self.rewrite_conf(authorization);
            let pid = self._server.id().expect("test NATS server has a PID");
            let status = std::process::Command::new("kill")
                .args(["-HUP", &pid.to_string()])
                .status()
                .expect("send SIGHUP to test NATS server");
            assert!(status.success(), "kill -HUP {pid} failed: {status}");
        }

        /// A realtime subscriber with the same permissions as the HUD and Conn.
        pub async fn realtime(&self) -> async_nats::Client {
            let (token, _) = keys().mint_realtime_grant(
                NodeId::new(),
                std::net::Ipv4Addr::LOCALHOST.into(),
                "alt",
                chrono::Utc::now().timestamp(),
                None,
                None,
            );
            async_nats::ConnectOptions::with_token(token)
                .connect(&self.websocket_url)
                .await
                .expect("connect with the test realtime grant")
        }

        /// Another connection of the Hub's own user, with its own statistics.
        pub async fn hub_again(&self) -> async_nats::Client {
            async_nats::ConnectOptions::with_nkey(keys().connect_seed())
                .connect(&self.url)
                .await
                .expect("connect as the test Hub")
        }

        /// A node's agent connection, as the agent makes it.
        pub async fn node(&self, node: &str, key: &KeyPair) -> async_nats::Client {
            async_nats::ConnectOptions::with_nkey(key.seed().expect("the test node has a seed"))
                .custom_inbox_prefix(subject::inbox(node))
                .connect(&self.url)
                .await
                .expect("connect with the test node key")
        }

        /// Waits until the server has handled every subscribe node `node` sent on `client` so far, so a message
        /// another connection publishes next reaches them.
        pub async fn node_synced(client: &async_nats::Client, node: &str) {
            let consumer = stream::node_consumer(node);
            let info = format!("$JS.API.CONSUMER.INFO.{}.{consumer}", stream::orders("alt"));
            synced(client, info).await;
        }

        /// The server's permission violations so far.
        pub fn violations(&self) -> Vec<String> {
            std::fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains("Violation"))
                .map(str::to_owned)
                .collect()
        }
    }

    /// Waits until the server has handled every operation `client` sent before: it answers `subject`, a JetStream API
    /// request the client may publish, on the same connection, and so only after them. `flush` is no such wait: it only
    /// writes the client's buffer to the socket, and the server can handle another connection's publish first.
    async fn synced(client: &async_nats::Client, subject: String) {
        client
            .request(subject, Default::default())
            .await
            .expect("nats-server answers a JetStream API request");
    }
}

#[cfg(test)]
mod unit_tests {
    use super::tests::{Live, SEED, keys};
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    };
    use std::time::Duration;

    #[tokio::test]
    async fn a_failed_kick_does_not_cancel_other_connections() {
        let connections =
            std::sync::Mutex::new((1..=130).collect::<std::collections::BTreeSet<_>>());
        let error = kick_connections(
            KICK_PAGE,
            |limit| {
                std::future::ready(Ok(connections
                    .lock()
                    .unwrap()
                    .iter()
                    .take(limit)
                    .copied()
                    .collect()))
            },
            |cid| {
                let connections = &connections;
                async move {
                    tokio::task::yield_now().await;
                    assert!(
                        connections.lock().unwrap().remove(&cid),
                        "kick {cid} repeated"
                    );
                    anyhow::ensure!(cid != 1, "failed to receive the first kick reply");
                    Ok(())
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "1 NATS KICK requests failed");
        assert!(
            connections.into_inner().unwrap().is_empty(),
            "some connections were skipped"
        );
    }

    /// Through a real `nats-server`: revoking node `a` ends all its connections, in `ORBIT` and in its own account and
    /// past the first page, and leaves node `b`'s and the Hub's, which sit in the same accounts.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_revocation_ends_every_connection_of_the_node_in_every_account(
        _app: laravel::Application,
    ) {
        use crate::presence::fetch_connz;
        const PAGE: usize = 2;
        let new = KeyPair::new_user;
        let (a, a_own, b, b_own) = (new(), new(), new(), new());
        let (live, _) = Live::start_in_accounts(&[
            ("a", &a, ACCOUNT),
            ("a", &a_own, "NODE_a"),
            ("b", &b, ACCOUNT),
            ("b", &b_own, "NODE_a"),
        ])
        .await;
        let mut state = crate::AppState::offline().await;
        state.nats = live.hub.clone();
        let users = async || {
            let mut kept = Vec::new();
            let mut revoked = 0;
            for (conn, user, _, _) in fetch_connz(&live.hub, PAGE).await.unwrap() {
                if user == "node-a" {
                    revoked += 1;
                } else {
                    kept.push((conn.cid, user));
                }
            }
            (revoked, kept)
        };

        let mut clients = Vec::new();
        for _ in 0..3 {
            for (node, key) in [("b", &b), ("a", &a), ("a", &a_own), ("b", &b_own)] {
                clients.push(live.node(node, key).await);
            }
        }
        let (revoked, kept) = users().await;
        assert_eq!((revoked, kept.len()), (6, 7), "{kept:?}");

        // A rotated key is refused before its connections end, so none of them comes back.
        live.forget(&a);
        live.forget(&a_own);
        disconnect_user(&state, &node_user("a"), PAGE)
            .await
            .unwrap();
        assert_eq!(users().await, (0, kept.clone()));

        live.forget(&b);
        live.forget(&b_own);
        let b = Wire {
            id: NodeId::new(),
            name: "b".into(),
            legacy: Some("b".into()),
            phase: None,
        };
        disconnect_node(&state, &b).await.unwrap();
        let (_, left) = users().await;
        assert_eq!(left, kept[..1], "only the Hub's connection stays");
        assert!(!left[0].1.starts_with("node-"));
    }

    /// A grant as a Hub from before the identities minted it, for the node called `name`.
    fn former_grant(keys: &Keys, name: &str) -> String {
        let grant = RealtimeGrant {
            node: name.into(),
            peer: std::net::Ipv4Addr::LOCALHOST.into(),
            prefix: "alt".into(),
            expires_at: chrono::Utc::now().timestamp() + REALTIME_GRANT_SECS,
            id: uuid::Uuid::new_v4(),
            profile: None,
            replay: false,
        };
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&grant).unwrap());
        let signature = mac(&keys.realtime_grant, body.as_bytes()).finalize();
        let signature = URL_SAFE_NO_PAD.encode(signature.into_bytes());
        format!("{body}.{signature}")
    }

    /// The callout of a Hub from before the identities, which lets in whoever has a grant of its own, under the name in it.
    async fn former_callout(state: crate::AppState, mut requests: async_nats::Subscriber) {
        while let Some(msg) = requests.next().await {
            let now = chrono::Utc::now().timestamp();
            let asked = request(&msg.payload).unwrap();
            let answer = authorize(
                &state.nats_keys,
                "alt",
                &asked,
                now,
                node_lifetime(),
                async |_, _| Err(UNKNOWN),
                async |_| true,
            );
            let reply = msg.reply.unwrap();
            state
                .nats
                .publish(reply, answer.await.into())
                .await
                .unwrap();
        }
    }

    /// The broker stays up while the Hub is upgraded, and with it the realtime connections that the Hub before let in under their
    /// nodes' names. The first revocation ends them, whatever their nodes are called by now, before it says that it is done. They get
    /// nothing after that and do not come back with their old grants. A connection of an identity that was not revoked goes on.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_revocation_ends_realtime_connections_from_before_the_identities(
        app: laravel::Application,
    ) {
        use access::AccessRemovalHook as _;

        let live = Live::boot().await;
        let mut state = (*crate::testing::state(&app).await).clone();
        state.nats = live.hub.clone();
        state.subject_prefix = "alt".into();
        state.nats_keys = std::sync::Arc::new(keys());
        // Devices without an agent, so nothing says that they had a name on NATS.
        let now = chrono::Utc::now();
        for (name, address) in [("phone", "127.0.0.1"), ("tablet", "10.44.0.41")] {
            db::access::insert_operator_node(name, address, "ios", now)
                .await
                .unwrap();
        }
        let serving = crate::testing::SERVING_NODE;
        db::access::add_grant("phone", serving, now).await.unwrap();

        let requests = subscribe(&state.nats).await.unwrap();
        let former = laravel::task::spawn(former_callout(state.clone(), requests));
        let connect = async |token: String| {
            async_nats::ConnectOptions::with_token(token)
                .connect(&live.websocket_url)
                .await
        };
        let grant = former_grant(&state.nats_keys, "phone");
        let mut sessions = Vec::new();
        // The second one has a name that no node has any more, and it looks like an identity.
        let renamed = NodeId::new().to_string();
        for token in [grant.clone(), former_grant(&state.nats_keys, &renamed)] {
            let client = connect(token).await.unwrap();
            let events = client.subscribe("alt.events.>").await.unwrap();
            client.flush().await.unwrap();
            sessions.push((client, events));
        }
        let users = async || {
            let all = crate::presence::fetch_connz(&live.hub, 100).await.unwrap();
            let users = all.into_iter().map(|(_, user, _, _)| user);
            let mut users: Vec<_> = users.filter(|user| user.starts_with("realtime-")).collect();
            users.sort();
            users
        };
        let mut before = [realtime_user(&renamed), realtime_user("phone")];
        before.sort();
        assert_eq!(users().await, before);

        former.abort();
        let _ = former.await;
        let requests = subscribe(&state.nats).await.unwrap();
        laravel::task::spawn(serve(state.clone(), requests));
        let id = db::node_ids::require("phone").await.unwrap();
        let peer = std::net::Ipv4Addr::LOCALHOST.into();
        let (new, _) =
            state
                .nats_keys
                .mint_realtime_grant(id, peer, "alt", now.timestamp(), None, None);
        let present = connect(new.clone()).await.unwrap();
        let mut heard = present.subscribe("alt.events.>").await.unwrap();
        present.flush().await.unwrap();

        // Of another device, so the phone's present connection is no concern of it.
        let change = access::Revocation::Grant { serving };
        AccessRemoval
            .revoke(&state, "tablet", change)
            .await
            .unwrap();
        assert_eq!(users().await, [realtime_user(&id.to_string())]);
        let event = r#"{"id":"private"}"#;
        live.hub
            .publish("alt.events.node.updated", event.into())
            .await
            .unwrap();
        live.hub.flush().await.unwrap();
        let limit = Duration::from_secs(5);
        assert!(
            tokio::time::timeout(limit, heard.next())
                .await
                .unwrap()
                .is_some()
        );
        for (_, events) in &mut sessions {
            let silent = tokio::time::timeout(Duration::from_millis(500), events.next()).await;
            assert!(
                silent.is_err() || silent.unwrap().is_none(),
                "it heard an event"
            );
        }
        assert!(
            connect(grant).await.is_err(),
            "the old grant is worth nothing"
        );

        // The device's own revocation ends its present one too.
        assert!(db::access::remove_grant("phone", serving).await.unwrap());
        AccessRemoval.revoke(&state, "phone", change).await.unwrap();
        assert_eq!(users().await, [""; 0]);
        assert!(connect(new).await.is_err());
    }

    /// Makes `bucket` as the Hub does.
    async fn hub_bucket(
        live: &Live,
        bucket: String,
    ) -> async_nats::jetstream::object_store::ObjectStore {
        crate::objects::bucket(&live.hub, bucket).await.unwrap()
    }

    /// Reads object `name` from node `node`'s in-bucket through the relay, as the agent does.
    async fn relay_read(
        client: &async_nats::Client,
        node: &str,
        name: &str,
    ) -> Result<Vec<u8>, orbit_proto::object::ReadError> {
        let mut reader = orbit_proto::object::Reader::new(client.clone(), "alt", node, name);
        let mut out = Vec::new();
        while let Some(chunk) = reader.next().await? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// Through a real `nats-server` with the callout and the object relay: node A writes an export into its out-bucket,
    /// the Hub checks it and hands it to node B's in-bucket, and B reads it back through the relay, several chunks
    /// long, without one permission violation. A database dump the Hub stores for B reads the same way.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_an_export_goes_from_one_node_to_another_through_their_own_buckets() {
        use orbit_proto::object;
        let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
        let live = Live::start(&[("a", &a), ("b", &b)]).await;
        for node in ["a", "b"] {
            crate::testing::ensure_node(node).await;
            db::node_wire::test_legacy(node, None).await;
        }
        // What the Hub sends a node is under the node's identity, while the agents still have their names.
        let in_of = async |node: &str| {
            let id = db::node_ids::require(node).await.unwrap();
            object::in_bucket("alt", &id.to_string())
        };
        laravel::task::spawn(crate::objects::serve(live.hub.clone(), "alt".into()));
        let out_a = hub_bucket(&live, object::out_bucket("alt", "a")).await;
        let (node_a, node_b) = (live.node("a", &a).await, live.node("b", &b).await);
        let export: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
        let written = object::write(
            &async_nats::jetstream::new(node_a.clone()),
            &object::out_bucket("alt", "a"),
            "transfer-0001",
            &mut &export[..],
            u64::MAX,
        )
        .await
        .unwrap();
        assert_eq!(written.bytes, export.len() as u64);
        assert_eq!(
            written.sha256,
            Sha256::digest(&export)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        crate::objects::copy_to_node(
            &live.hub,
            &out_a,
            true,
            &object::out_bucket("alt", "a"),
            in_of("b").await,
            "transfer-0001",
        )
        .await
        .unwrap();
        assert_eq!(
            relay_read(&node_b, "b", "transfer-0001").await.unwrap(),
            export
        );
        crate::objects::put_in(
            &live.hub,
            in_of("b").await,
            "dump-0001.sql",
            &mut &b"SELECT 1;"[..],
        )
        .await
        .unwrap();
        assert_eq!(
            relay_read(&node_b, "b", "dump-0001.sql").await.unwrap(),
            b"SELECT 1;"
        );
        assert_eq!(
            relay_read(&node_b, "b", "nothing-here").await,
            Err(object::ReadError::Missing)
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(live.violations(), Vec::<String>::new());
        // Node A asks for B's objects: its relay subject names A, so the relay looks in A's in-bucket only.
        assert_eq!(
            relay_read(&node_a, "a", "transfer-0001").await,
            Err(object::ReadError::Missing)
        );
        assert!(relay_read(&node_a, "b", "transfer-0001").await.is_err());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let violations = live.violations();
        assert!(
            violations.iter().any(|v| v.contains("alt.agent.b.object")),
            "{violations:?}"
        );
    }

    /// Through a real `nats-server` with the callout and the object relay: a node has no JetStream read API on any
    /// bucket, not even its own, makes, changes or purges no bucket, cannot have stored bytes or a relay answer sent to
    /// another node's subjects, and cannot make the Hub follow metadata that names another bucket.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_node_cannot_read_a_bucket_or_choose_where_stored_bytes_go() {
        use orbit_proto::object;
        use std::time::Duration;
        let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
        let live = Live::start(&[("a", &a), ("b", &b)]).await;
        for node in ["a", "b"] {
            crate::testing::ensure_node(node).await;
            db::node_wire::test_legacy(node, None).await;
        }
        // What the Hub sends a node is under the node's identity, while the agents still have their names.
        let in_of = async |node: &str| {
            let id = db::node_ids::require(node).await.unwrap();
            object::in_bucket("alt", &id.to_string())
        };
        laravel::task::spawn(crate::objects::serve(live.hub.clone(), "alt".into()));
        let (out_a, in_a) = (object::out_bucket("alt", "a"), in_of("a").await);
        let out_store = hub_bucket(&live, out_a.clone()).await;
        hub_bucket(&live, in_a.clone()).await;
        let in_b = in_of("b").await;
        crate::objects::put_in(&live.hub, in_b, "dump-0001.sql", &mut &b"secret"[..])
            .await
            .unwrap();
        crate::objects::put_in(
            &live.hub,
            in_a.clone(),
            "mine-0001",
            &mut &b"FORGED-ORDER"[..],
        )
        .await
        .unwrap();
        let client = live.node("a", &a).await;
        let quick = Duration::from_secs(1);
        // A raw API request: Some(answer) when the server answered without an error.
        let request = async |api: String, body: Value| {
            let answer = tokio::time::timeout(quick, client.request(api, body.to_string().into()))
                .await
                .ok()?
                .ok()?;
            serde_json::from_slice::<Value>(&answer.payload)
                .ok()
                .filter(|v| v.get("error").is_none())
        };
        for bucket in [&out_a, &in_a, &in_of("b").await] {
            let stream = format!("OBJ_{bucket}");
            for (api, body) in [
                (format!("$JS.API.STREAM.INFO.{stream}"), json!({})),
                (format!("$JS.API.DIRECT.GET.{stream}"), json!({"seq": 1})),
                (
                    format!("$JS.API.STREAM.MSG.GET.{stream}"),
                    json!({"seq": 1}),
                ),
                (
                    format!("$JS.API.CONSUMER.CREATE.{stream}"),
                    json!({"stream_name": stream}),
                ),
                (format!("$JS.API.STREAM.PURGE.{stream}"), json!({})),
                (format!("$JS.API.STREAM.DELETE.{stream}"), json!({})),
                (
                    format!("$JS.API.STREAM.UPDATE.{stream}"),
                    json!({"name": stream}),
                ),
            ] {
                assert_eq!(request(api.clone(), body).await, None, "{api}");
            }
        }
        assert_eq!(
            request(
                "$JS.API.STREAM.CREATE.OBJ_alt-in-c".into(),
                json!({"name": "OBJ_alt-in-c"})
            )
            .await,
            None
        );
        // Stored bytes and relay answers never reach another node's subjects.
        let mut orders = live.hub.subscribe("alt.agent.b.orders").await.unwrap();
        live.hub.flush().await.unwrap();
        let ask = serde_json::to_vec(&object::ReadRequest {
            name: "mine-0001".into(),
            after: 0,
            batch: Some(8),
            max_bytes: None,
            inbox: None,
        })
        .unwrap();
        client
            .publish_with_reply(
                subject::object_read("alt", "a"),
                "alt.agent.b.orders",
                ask.into(),
            )
            .await
            .unwrap();
        client
            .publish_with_reply(
                format!("$JS.API.DIRECT.GET.OBJ_{in_a}"),
                "alt.agent.b.orders",
                json!({"seq": 1}).to_string().into(),
            )
            .await
            .unwrap();
        client.flush().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), orders.next())
                .await
                .is_err(),
            "stored bytes reached another node's orders"
        );
        // Metadata that links to node B's in-bucket: the Hub refuses to copy it.
        let js = async_nats::jetstream::new(client.clone());
        let mut forged =
            serde_json::to_value(out_store.put("forge-0001", &mut &b"x"[..]).await.unwrap())
                .unwrap();
        forged["nuid"] = json!("forge-0001");
        forged["options"] = json!({"link": {"bucket": in_of("b").await, "name": "dump-0001.sql"}});
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("Nats-Rollup", "sub");
        js.publish_with_headers(
            object::meta_subject(&out_a, "forge-0001"),
            headers,
            forged.to_string().into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();
        let copied = crate::objects::copy_to_node(
            &live.hub,
            &out_store,
            true,
            &out_a,
            object::in_bucket("alt", "c"),
            "forge-0001",
        )
        .await;
        assert!(copied.unwrap_err().starts_with("object.refused"));
    }

    /// Through a real `nats-server` with the callout: a node receives only its own calls and can answer each once. Its
    /// second answer, its subscription to another node's calls and its own requests on another node's `.rpc` subject
    /// reach nobody.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_node_receives_only_its_own_calls_and_answers_each_once() {
        use std::time::Duration;
        let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
        let live = Live::start(&[("a", &a), ("b", &b)]).await;
        let (node_a, node_b) = (live.node("a", &a).await, live.node("b", &b).await);
        let mut own = node_a.subscribe(subject::rpc("alt", "a")).await.unwrap();
        let mut stolen = node_a.subscribe(subject::rpc("alt", "b")).await.unwrap();
        let mut b_calls = node_b.subscribe(subject::rpc("alt", "b")).await.unwrap();
        Live::node_synced(&node_a, "a").await;
        Live::node_synced(&node_b, "b").await;
        let mut answers = live.hub.subscribe("_INBOX.gw.call-1").await.unwrap();
        live.hub.flush().await.unwrap();
        live.hub
            .publish_with_reply(subject::rpc("alt", "a"), "_INBOX.gw.call-1", "ask".into())
            .await
            .unwrap();
        live.hub.flush().await.unwrap();
        let call = tokio::time::timeout(Duration::from_secs(2), own.next())
            .await
            .expect("node a gets its call")
            .unwrap();
        let reply = call.reply.expect("the call names its reply subject");
        node_a.publish(reply.clone(), "first".into()).await.unwrap();
        node_a.publish(reply, "second".into()).await.unwrap();
        node_a.flush().await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), answers.next())
            .await
            .expect("the first answer arrives")
            .unwrap();
        assert_eq!(&first.payload[..], b"first");
        assert!(
            tokio::time::timeout(Duration::from_secs(1), answers.next())
                .await
                .is_err(),
            "a second answer to one call got through"
        );
        // A call for node b reaches b only.
        live.hub
            .publish_with_reply(subject::rpc("alt", "b"), "_INBOX.gw.call-2", "ask".into())
            .await
            .unwrap();
        live.hub.flush().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), b_calls.next())
                .await
                .is_ok()
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), stolen.next())
                .await
                .is_err(),
            "node a read node b's call"
        );
        // Node a cannot ask node b anything.
        node_a
            .publish(subject::rpc("alt", "b"), "forged".into())
            .await
            .unwrap();
        node_a.flush().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), b_calls.next())
                .await
                .is_err(),
            "node a published a call to node b"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        let violations = live.violations();
        assert!(
            violations.iter().any(|v| v.contains("alt.agent.b.rpc")),
            "{violations:?}"
        );
    }

    /// Through a real `nats-server` with the callout: a node that names a reply subject it never received a request for,
    /// the Hub's inbox or another node's, gets nothing there.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_forged_reply_subject_gets_nothing() {
        use std::time::Duration;
        let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
        let live = Live::start(&[("a", &a), ("b", &b)]).await;
        let node_a = live.node("a", &a).await;
        let node_b = live.node("b", &b).await;
        let mut hub_inbox = live.hub.subscribe("_INBOX.gw.>").await.unwrap();
        let mut b_inbox = node_b.subscribe("_INBOX.b.>").await.unwrap();
        live.hub.flush().await.unwrap();
        node_b.flush().await.unwrap();
        for target in ["_INBOX.gw.forged", "_INBOX.b.forged", "_INBOX.forged"] {
            node_a.publish(target, "forged".into()).await.unwrap();
        }
        node_a.flush().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), hub_inbox.next())
                .await
                .is_err(),
            "a forged answer reached the Hub"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), b_inbox.next())
                .await
                .is_err(),
            "a forged answer reached node b"
        );
    }

    /// A node's answers for the round trip test: `process.logs` and `database.tables`.
    struct Answers;

    impl orbit_proto::rpc::Handler for Answers {
        fn process_logs(
            &self,
            call: orbit_proto::rpc::ProcessLogs,
        ) -> Result<orbit_proto::rpc::ProcessLogsReply, String> {
            Ok(orbit_proto::rpc::ProcessLogsReply {
                unit: format!("alt-process-{}-{}.service", call.process_id, call.name),
                output: format!("{} lines", call.lines),
            })
        }
        fn schedule_logs(
            &self,
            _: orbit_proto::rpc::ScheduleLogs,
        ) -> Result<orbit_proto::rpc::ScheduleLogsReply, String> {
            Err("unexpected Schedule logs call".into())
        }

        fn tool_scan(
            &self,
            _: orbit_proto::rpc::ToolScan,
        ) -> Result<orbit_proto::rpc::ToolScanReply, String> {
            Err("not here".into())
        }
        fn database_tables(
            &self,
            call: orbit_proto::rpc::DatabaseTables,
        ) -> Result<orbit_proto::rpc::TableNames, String> {
            Ok(orbit_proto::rpc::TableNames {
                tables: vec![call.login.database.clone(), call.login.password.clone()],
            })
        }
        fn database_schema(
            &self,
            _: orbit_proto::rpc::DatabaseSchema,
        ) -> Result<orbit_proto::rpc::SchemaTables, String> {
            Err("not here".into())
        }
        fn database_query(
            &self,
            _: orbit_proto::rpc::DatabaseQuery,
        ) -> Result<orbit_proto::rpc::QueryRows, String> {
            Err("database.query_refused: no".into())
        }
    }

    /// Through a real `nats-server` with the callout: the Hub's `process.logs` and `database.tables` calls reach the
    /// node's call server under the node's own permissions and come back typed, the login sealed on the way; a call to a
    /// node with no call server fails at once.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_process_logs_and_database_tables_round_trip() {
        use orbit_proto::rpc;
        use std::time::Duration;
        let a = KeyPair::new_user();
        let live = Live::start(&[("a", &a)]).await;
        let key = std::sync::Arc::new(orbit_proto::seal::SealKey::generate());
        let recipient = key.public();
        let node_a = live.node("a", &a).await;
        tokio::spawn(async move {
            rpc::serve(node_a, "alt", "a", key, std::sync::Arc::new(Answers)).await
        });
        let expires = chrono::Utc::now() + chrono::Duration::seconds(30);
        let wait = Duration::from_secs(5);
        let logs = rpc::ProcessLogs {
            process_id: 7,
            name: "worker".into(),
            instance_id: None,
            production: false,
            runtime: rpc::ProcessRuntime::Systemd,
            lines: 20,
        };
        let request = rpc::request(&logs, "a", &recipient, expires).unwrap();
        let mut answer = None;
        // The call server subscribes on its own task; ask until it does.
        for _ in 0..50 {
            match rpc::send::<rpc::ProcessLogs>(&live.hub, "alt", "a", &request, wait).await {
                Err(rpc::CallError::NoResponders) => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                other => {
                    answer = Some(other.unwrap());
                    break;
                }
            }
        }
        assert_eq!(
            answer.expect("the node answers").into_result().unwrap(),
            rpc::ProcessLogsReply {
                unit: "alt-process-7-worker.service".into(),
                output: "20 lines".into(),
            }
        );
        let tables = rpc::DatabaseTables {
            login: rpc::DatabaseLogin {
                driver: rpc::SqlDriver::Pgsql,
                address: "10.0.0.5".into(),
                port: 5432,
                database: "shop".into(),
                username: "shop".into(),
                password: "pw-sealed".into(),
            },
        };
        let request = rpc::request(&tables, "a", &recipient, expires).unwrap();
        assert!(
            !String::from_utf8_lossy(&serde_json::to_vec(&request).unwrap()).contains("pw-sealed")
        );
        let names = rpc::send::<rpc::DatabaseTables>(&live.hub, "alt", "a", &request, wait)
            .await
            .unwrap()
            .into_result()
            .unwrap();
        assert_eq!(names.tables, ["shop", "pw-sealed"]);
        // A call sealed for another node does not open; one to a node without a call server fails at once.
        let other = rpc::request(&tables, "b", &recipient, expires).unwrap();
        let refused = rpc::send::<rpc::DatabaseTables>(&live.hub, "alt", "a", &other, wait)
            .await
            .unwrap()
            .into_result()
            .unwrap_err();
        assert!(refused.starts_with("seal.refused"), "{refused}");
        assert_eq!(
            rpc::send::<rpc::DatabaseTables>(&live.hub, "alt", "b", &request, wait).await,
            Err(rpc::CallError::NoResponders)
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(live.violations(), Vec::<String>::new());
    }

    /// An authorization request as `nats-server` sends it.
    fn auth_request(opts: Value, nonce: &str) -> Vec<u8> {
        let server = KeyPair::new_server();
        jwt(
            &server,
            json!({"nats": {
                "server_id": {"name": "s", "host": "h", "id": "NSERVER"},
                "user_nkey": "UCONNECTION",
                "client_info": {"host": "10.0.0.2", "id": 7, "kind": "Client", "type": "nats", "nonce": nonce},
                "connect_opts": opts,
            }}),
        )
        .into_bytes()
    }

    fn signed_by(key: &KeyPair, nonce: &str) -> Value {
        json!({
            "protocol": 1,
            "nkey": key.public_key(),
            "sig": URL_SAFE_NO_PAD.encode(key.sign(nonce.as_bytes()).unwrap()),
        })
    }

    /// The verified claims of a JWT `issuer` signed.
    fn verified(issuer: &KeyPair, token: &str) -> Value {
        let (signing, sig) = token.rsplit_once('.').unwrap();
        KeyPair::from_public_key(&issuer.public_key())
            .unwrap()
            .verify(signing.as_bytes(), &URL_SAFE_NO_PAD.decode(sig).unwrap())
            .expect("signed by the issuer");
        claims(token.as_bytes()).unwrap()
    }

    async fn answer(payload: &[u8], node: &KeyPair) -> Value {
        let public = node.public_key();
        let response = authorize(
            &keys(),
            "alt",
            &request(payload).expect("a readable request"),
            1000,
            node_lifetime(),
            async |key: String, _: &str| {
                let agent = Agent {
                    token: "a".into(),
                    named: false,
                    websocket: false,
                };
                (key == public).then_some(agent).ok_or(UNKNOWN)
            },
            async |_| true,
        )
        .await;
        verified(&keys().issuer, &response)
    }

    #[test]
    fn the_seed_gives_fixed_keys_and_a_config_with_public_keys_only() {
        let (a, b) = (keys(), keys());
        assert_eq!(a.issuer.public_key(), b.issuer.public_key());
        assert!(a.issuer.public_key().starts_with('A'));
        assert!(a.former.public_key().starts_with('U'));
        let conf = a.server_config();
        assert!(conf.contains(&a.issuer.public_key()));
        assert!(conf.contains(&a.former.public_key()));
        assert!(!conf.contains(&a.connect_seed()));
        assert!(!conf.contains(SEED.trim_start_matches("base64:")));
        assert!(Keys::from_seed("base64:AAAA").is_err());
        assert!(Keys::from_seed("plain").is_err());
    }

    #[test]
    fn a_rotation_admits_the_new_user_before_it_connects_and_the_former_until_it_is_retired() {
        let legacy = keys();
        let (hub, former) = (legacy.hub.public_key(), legacy.former.public_key());
        assert_ne!(hub, former);
        for (phase, users, connects) in [
            (Phase::Legacy, vec![&former], &former),
            (Phase::Admitted, vec![&hub, &former], &former),
            (Phase::Active, vec![&hub, &former], &hub),
            (Phase::Retired, vec![&hub], &hub),
        ] {
            let keys = keys().in_phase(phase);
            let authorization = keys.authorization();
            assert_eq!(authorization.users(), users, "{phase:?}");
            assert_eq!(authorization.hub.as_ref(), Some(users[0]), "{phase:?}");
            assert_eq!(authorization.former.as_ref(), users.get(1).copied());
            let user = KeyPair::from_seed(&keys.connect_seed()).unwrap();
            assert_eq!(&user.public_key(), connects, "{phase:?}");
            assert_eq!(keys.authorization().issuer, legacy.issuer.public_key());
        }
    }

    #[test]
    fn a_node_asks_for_its_inventory_and_firewall_only_on_its_own_subjects() {
        for websocket in [false, true] {
            let (publish, subscribe) = node_permissions("alt", "mac", websocket);
            for endpoint in ["instance_inventory", "firewall_confirm", "database_servers"] {
                let asks = |s: &&String| s.ends_with(&format!(".{endpoint}"));
                assert_eq!(
                    publish.iter().filter(asks).collect::<Vec<_>>(),
                    [&format!("alt.agent.mac.{endpoint}")]
                );
                assert!(!subscribe.iter().any(|s| asks(&s)));
            }
            assert!(!publish.iter().any(|s| s.starts_with("_INBOX.")));
        }
    }

    #[tokio::test]
    async fn a_node_that_signs_with_its_key_gets_only_its_own_subjects() {
        let node = KeyPair::new_user();
        let response = answer(&auth_request(signed_by(&node, "n0nce"), "n0nce"), &node).await;
        assert_eq!(response["aud"], "NSERVER");
        assert_eq!(response["sub"], "UCONNECTION");
        assert_eq!(response["nats"]["type"], "authorization_response");
        let user = verified(&keys().issuer, response["nats"]["jwt"].as_str().unwrap());
        assert_eq!(user["aud"], ACCOUNT);
        assert_eq!(user["sub"], "UCONNECTION");
        assert!((1000 + 3300..=1000 + 3900).contains(&user["exp"].as_i64().unwrap()));
        let publish = user["nats"]["pub"]["allow"].as_array().unwrap();
        let subscribe = user["nats"]["sub"]["allow"].as_array().unwrap();
        assert!(publish.contains(&json!("$JS.API.CONSUMER.MSG.NEXT.ALT_ORDERS.node-a")));
        assert!(publish.contains(&json!("alt.agent.a.receipts")));
        assert!(publish.contains(&json!("$KV.alt_presence.a")));
        assert!(publish.contains(&json!("$KV.alt_node_state.a")));
        assert!(publish.contains(&json!("alt.agent.a.progress")));
        assert!(publish.contains(&json!("alt.agent.a.schedule_runs")));
        assert!(publish.contains(&json!("alt.agent.a.power")));
        for kept in ["ai_router_credential", "model_forwarding", "model_access"] {
            assert!(publish.contains(&json!(format!("alt.agent.a.{kept}"))));
        }
        let guard = |subject: &serde_json::Value| subject.as_str().unwrap().contains("guard");
        assert!(!publish.iter().chain(subscribe).any(guard));
        assert!(publish.contains(&json!("alt.agent.a.egress_policy")));
        assert_eq!(
            subscribe,
            &vec![
                json!("_INBOX.a.>"),
                json!("alt.agent.a.rpc"),
                json!("alt.agent.a.managed.changed"),
                json!("alt.conn.inventory_changed"),
                json!("$KV.alt_egress_policy.a"),
                json!("alt.model_forwarding.changed"),
                json!("alt.agent.a.model_access_updates"),
                json!("alt.model_access.changed")
            ]
        );
        // One answer per received request, with room for the longest supported call. No inbox publish.
        let ttl = user["nats"]["resp"]["ttl"].as_u64().unwrap();
        assert_eq!(user["nats"]["resp"]["max"], 1);
        for kind in [
            orbit_proto::rpc::kind::DATABASE_TABLES,
            orbit_proto::rpc::kind::DATABASE_SCHEMA,
            orbit_proto::rpc::kind::DATABASE_QUERY,
            orbit_proto::rpc::kind::PROCESS_LOGS,
            orbit_proto::rpc::kind::TOOL_SCAN,
        ] {
            assert!(
                crate::operations::call_timeout(kind) <= Duration::from_nanos(ttl),
                "{kind}"
            );
        }
        assert_eq!(
            Duration::from_nanos(ttl),
            crate::operations::call_timeout(orbit_proto::rpc::kind::DATABASE_QUERY),
        );
        assert!(
            !publish
                .iter()
                .any(|s| s.as_str().unwrap().starts_with("_INBOX"))
        );
    }

    /// Nodes that authenticate in the same second expire spread out, each within five minutes of an hour. A realtime
    /// session still ends exactly with its grant.
    #[tokio::test]
    async fn node_sessions_expire_spread_within_five_minutes_of_an_hour() {
        let node = KeyPair::new_user();
        let payload = auth_request(signed_by(&node, "n0nce"), "n0nce");
        let user = async |payload: &[u8]| {
            let response = answer(payload, &node).await;
            verified(&keys().issuer, response["nats"]["jwt"].as_str().unwrap())
        };
        let mut expiries = std::collections::BTreeSet::new();
        for _ in 0..200 {
            let user = user(&payload).await;
            assert_eq!(user["iat"], 1000);
            expiries.insert(user["exp"].as_i64().unwrap());
        }
        let bounds = 1000 + LIFETIME_SECS - 300..=1000 + LIFETIME_SECS + 300;
        assert!(expiries.iter().all(|exp| bounds.contains(exp)));
        // 200 even draws from 601 seconds: about 170 differ, on both sides of the hour.
        assert!(expiries.len() > 100, "{expiries:?}");
        assert!(expiries.first() < Some(&(1000 + LIFETIME_SECS)));
        assert!(expiries.last() > Some(&(1000 + LIFETIME_SECS)));

        let peer = "10.0.0.2".parse().unwrap();
        let (token, expires_at) =
            keys().mint_realtime_grant(NodeId::new(), peer, "alt", 900, None, None);
        let realtime = realtime_request(json!({"auth_token": token}), "10.0.0.2");
        for _ in 0..20 {
            assert_eq!(user(&realtime).await["exp"], expires_at);
        }
    }

    #[test]
    fn a_node_may_not_publish_orders_or_touch_another_node() {
        let (publish, subscribe) = node_permissions("alt", "a", false);
        for subject in publish.iter().chain(&subscribe) {
            assert!(!subject.contains(".b."), "{subject}");
            assert!(!subject.contains("node-b"), "{subject}");
            assert!(!subject.contains("orders"), "{subject}");
            assert!(!subject.contains('*'), "{subject}");
            assert!(!subject.starts_with("$JS.API.STREAM"), "{subject}");
        }
        assert!(
            publish.iter().all(|s| s.starts_with("$JS.")
                || s.starts_with("alt.")
                || s == "$O.alt-out-a.>"
                || s == "$KV.alt_presence.a"
                || s == "$KV.alt_node_state.a"),
            "{publish:?}"
        );
        // Presence and state: a put on its own two keys only, and no JetStream API for any KV bucket.
        assert!(
            publish
                .iter()
                .filter(|s| s.starts_with("$JS.API."))
                .all(|s| s.contains(".ALT_ORDERS.node-a")),
            "{publish:?}"
        );
        // Managed inventory: node may request its own managed list and receive its own policy notices only.
        assert!(publish.contains(&"alt.agent.a.managed".to_owned()));
        assert!(subscribe.contains(&"alt.agent.a.managed.changed".to_owned()));
        // Objects: write into its own out-bucket and ask the relay; no JetStream read API on any bucket.
        assert!(publish.contains(&"$O.alt-out-a.>".to_owned()));
        assert!(publish.contains(&"alt.agent.a.object".to_owned()));
        for subject in &publish {
            assert!(!subject.contains("OBJ_"), "{subject}");
            assert!(!subject.contains("DIRECT"), "{subject}");
            assert!(!subject.contains("-in-"), "{subject}");
        }
    }

    #[tokio::test]
    async fn anonymous_unknown_and_forged_connections_are_refused() {
        let node = KeyPair::new_user();
        let stranger = KeyPair::new_user();
        let mut forged = signed_by(&stranger, "n0nce");
        forged["nkey"] = json!(node.public_key());
        let mut wrong_nonce = signed_by(&node, "other");
        wrong_nonce["nkey"] = json!(node.public_key());
        for (opts, error) in [
            (json!({"protocol": 1}), "nats.credentials_required"),
            (
                json!({"protocol": 1, "user": "a", "pass": "b"}),
                "nats.credentials_required",
            ),
            (
                json!({"protocol": 1, "auth_token": "wrong"}),
                "nats.connection_refused",
            ),
            (signed_by(&stranger, "n0nce"), "nats.node_unknown"),
            (forged, "nats.signature_invalid"),
            (wrong_nonce, "nats.signature_invalid"),
        ] {
            let response = answer(&auth_request(opts, "n0nce"), &node).await;
            assert_eq!(response["nats"]["error"], error);
            assert!(response["nats"].get("jwt").is_none());
        }
        // A WebSocket or leaf connection is never a node.
        let ws = realtime_request(signed_by(&node, "n0nce"), "10.0.0.2");
        let response = answer(&ws, &node).await;
        assert_eq!(response["nats"]["error"], "nats.grant_required");
    }

    #[test]
    fn an_unreadable_request_gets_no_answer() {
        assert!(request(b"not a jwt").is_none());
    }

    #[test]
    fn issued_node_keys_are_user_keys() {
        let (public, seed) = issue_node_key();
        assert!(public.starts_with('U'));
        assert!(seed.starts_with("SU"));
        assert_eq!(KeyPair::from_seed(&seed).unwrap().public_key(), public);
    }

    fn realtime_request(opts: Value, host: &str) -> Vec<u8> {
        let mut claims = claims(&auth_request(opts, "n0nce")).unwrap();
        claims["nats"]["client_info"]["type"] = json!("websocket");
        claims["nats"]["client_info"]["host"] = json!(host);
        jwt(&KeyPair::new_server(), claims).into_bytes()
    }

    #[tokio::test]
    async fn a_realtime_grant_only_receives_record_events_until_its_original_expiry() {
        let keys = keys();
        let laptop = NodeId::new();
        for (profile, subjects) in [
            (None, json!(["alt.events.>"])),
            (Some(7), json!(["alt.events.>", "alt.profiles.7.>"])),
        ] {
            let (token, expires_at) = keys.mint_realtime_grant(
                laptop,
                "10.0.0.2".parse().unwrap(),
                "alt",
                900,
                profile,
                None,
            );
            let request = realtime_request(json!({"auth_token": token}), "::ffff:10.0.0.2");
            let response = answer(&request, &KeyPair::new_user()).await;
            let user = verified(&keys.issuer, response["nats"]["jwt"].as_str().unwrap());
            assert_eq!(user["name"], format!("realtime-{laptop}"));
            assert_eq!(user["exp"], expires_at);
            assert_eq!(expires_at, 900 + REALTIME_GRANT_SECS);
            assert_eq!(user["nats"]["pub"], json!({"deny": [">"]}));
            assert_eq!(user["nats"]["sub"]["allow"], subjects);
            assert!(user["nats"].get("resp").is_none());
        }
    }

    #[tokio::test]
    async fn a_replay_grant_can_only_publish_pulls_for_its_consumer() {
        let keys = keys();
        let id = uuid::Uuid::new_v4();
        let (token, _) = keys.mint_realtime_grant(
            NodeId::new(),
            "10.0.0.2".parse().unwrap(),
            "alt",
            900,
            Some(7),
            Some(id),
        );
        let request = realtime_request(json!({"auth_token": token}), "10.0.0.2");
        let response = answer(&request, &KeyPair::new_user()).await;
        let user = verified(&keys.issuer, response["nats"]["jwt"].as_str().unwrap());
        assert_eq!(
            user["nats"]["pub"],
            json!({"allow": [format!("alt.replay.{id}")]}),
        );
        assert_eq!(
            user["nats"]["sub"]["allow"],
            json!([
                "alt.events.>",
                "alt.profiles.7.>",
                format!("_INBOX.realtime-{id}.>")
            ]),
        );
        assert!(user["nats"].get("resp").is_none());
    }

    #[tokio::test]
    async fn a_realtime_connection_requires_a_signed_unexpired_grant_for_its_peer_and_prefix() {
        let keys = keys();
        let node = KeyPair::new_user();
        let peer = "10.0.0.2".parse().unwrap();
        let laptop = NodeId::new();
        let (valid, _) = keys.mint_realtime_grant(laptop, peer, "alt", 900, None, None);
        let (expired, _) = keys.mint_realtime_grant(laptop, peer, "alt", 100, None, None);
        let (other_prefix, _) = keys.mint_realtime_grant(laptop, peer, "another", 900, None, None);
        let (body, signature) = valid.split_once('.').unwrap();
        let mut forged = URL_SAFE_NO_PAD.decode(signature).unwrap();
        forged[0] ^= 1;
        let forged = format!("{body}.{}", URL_SAFE_NO_PAD.encode(forged));
        for (opts, peer, error) in [
            (json!({}), "10.0.0.2", "nats.grant_required"),
            (
                json!({"auth_token": expired}),
                "10.0.0.2",
                "nats.grant_invalid",
            ),
            (
                json!({"auth_token": forged}),
                "10.0.0.2",
                "nats.grant_invalid",
            ),
            (
                json!({"auth_token": "api-token"}),
                "10.0.0.2",
                "nats.grant_invalid",
            ),
            (
                json!({"auth_token": "Bearer api-token"}),
                "10.0.0.2",
                "nats.grant_invalid",
            ),
            (
                json!({"auth_token": other_prefix}),
                "10.0.0.2",
                "nats.grant_invalid",
            ),
            (
                json!({"auth_token": valid}),
                "10.0.0.3",
                "nats.grant_invalid",
            ),
            (json!({"auth_token": valid}), "", "nats.grant_invalid"),
        ] {
            let response = answer(&realtime_request(opts, peer), &node).await;
            assert_eq!(response["nats"]["error"], error);
            assert!(response["nats"].get("jwt").is_none());
        }
        let plain = auth_request(json!({"auth_token": valid}), "n0nce");
        let response = answer(&plain, &node).await;
        assert_eq!(response["nats"]["error"], "nats.connection_refused");
    }

    /// A Hub auth callout responder the test owns: aborting its handle stops the callout while `nats-server` keeps
    /// running, and spawning another restores it. It admits node `node` with `key`, and its user JWTs expire
    /// `lifetime` seconds from now. It also answers the `exp` of the last user JWT it signed.
    async fn hub_callout(
        live: &Live,
        node: &str,
        key: &KeyPair,
        lifetime: i64,
    ) -> (tokio::task::JoinHandle<()>, Arc<AtomicI64>) {
        let mut requests = subscribe(&live.hub)
            .await
            .expect("subscribe the test Hub callout");
        let answers = live.hub.clone();
        let (known, node) = (key.public_key(), node.to_owned());
        let signed_exp = Arc::new(AtomicI64::new(0));
        let exp = Arc::clone(&signed_exp);
        let responder = tokio::spawn(async move {
            while let Some(msg) = requests.next().await {
                let Some(reply) = msg.reply else { continue };
                let Some(req) = request(&msg.payload) else {
                    continue;
                };
                let now = chrono::Utc::now().timestamp();
                exp.store(now + lifetime, Ordering::SeqCst);
                let answer = authorize(
                    &keys(),
                    "alt",
                    &req,
                    now,
                    lifetime,
                    async |k, _| {
                        let agent = Agent {
                            token: node.clone(),
                            named: false,
                            websocket: false,
                        };
                        (k == known).then_some(agent).ok_or(UNKNOWN)
                    },
                    async |_| true,
                )
                .await;
                let _ = answers.publish(reply, answer.into()).await;
            }
        });
        hub_synced(live).await;
        (responder, signed_exp)
    }

    /// The latest [`tokio::time::Instant`] that is not after the whole-second JWT `exp` `exp_secs`, from one reading
    /// of both clocks. Read `now_inst` before `now_sys`: the time between them only moves the deadline earlier.
    fn exp_deadline(
        exp_secs: i64,
        now_sys: std::time::SystemTime,
        now_inst: tokio::time::Instant,
    ) -> tokio::time::Instant {
        let exp = std::time::UNIX_EPOCH + Duration::from_secs(u64::try_from(exp_secs).unwrap_or(0));
        now_inst + exp.duration_since(now_sys).unwrap_or_default()
    }

    #[test]
    fn exp_deadline_never_overestimates_a_whole_second_exp() {
        let inst = tokio::time::Instant::now();
        let at = |millis| std::time::UNIX_EPOCH + Duration::from_millis(millis);
        // Minted at 100.999s with a 6s lifetime: `exp` is 106, 5.001s away, not 6s.
        assert_eq!(
            exp_deadline(106, at(100_999), inst),
            inst + Duration::from_millis(5_001)
        );
        assert_eq!(
            exp_deadline(106, at(100_000), inst),
            inst + Duration::from_secs(6)
        );
        // An `exp` already passed is now, never later.
        assert_eq!(exp_deadline(106, at(106_500), inst), inst);
    }

    /// Waits until the server has handled everything the Hub connection sent so far.
    async fn hub_synced(live: &Live) {
        live.hub
            .request("$JS.API.INFO", Default::default())
            .await
            .expect("nats-server answers a JetStream API request");
    }

    /// Node `a` connecting with `key`, once, as its agent does.
    async fn connect_a(
        live: &Live,
        key: &KeyPair,
    ) -> Result<async_nats::Client, async_nats::ConnectError> {
        async_nats::ConnectOptions::with_nkey(key.seed().unwrap())
            .custom_inbox_prefix(subject::inbox("a"))
            .connect(&live.url)
            .await
    }

    /// One round trip of node `a`'s own traffic: the Hub's call reaches `a`, and `a`'s receipt reaches the Hub.
    async fn exchange(
        live: &Live,
        node: &async_nats::Client,
        calls: &mut async_nats::Subscriber,
        receipts: &mut async_nats::Subscriber,
    ) -> anyhow::Result<()> {
        let wait = Duration::from_secs(1);
        live.hub
            .publish(subject::rpc("alt", "a"), "call".into())
            .await?;
        let call = tokio::time::timeout(wait, calls.next())
            .await?
            .context("the call subscription ended")?;
        anyhow::ensure!(call.payload.as_ref() == b"call");
        node.publish(subject::receipts("alt", "a"), "receipt".into())
            .await?;
        let receipt = tokio::time::timeout(wait, receipts.next())
            .await?
            .context("the receipt subscription ended")?;
        anyhow::ensure!(receipt.payload.as_ref() == b"receipt");
        Ok(())
    }

    /// Through a real `nats-server`, with only the Hub's auth callout responder stopped: a fresh credential and an
    /// expired one are refused, the established session keeps its permitted traffic until its JWT expires, the server
    /// then disconnects it and refuses its reconnect, and a restarted responder admits fresh connections again.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_hub_callout_outage_refuses_new_connections_and_ends_sessions_at_expiry() {
        // Long enough to outlast the broker's 2s callout timeout below with room to spare, even when the JWT's
        // whole-second `exp` loses almost a second.
        const SESSION_SECS: i64 = 6;
        let key = KeyPair::new_user();
        let live = Live::boot().await;
        let mut receipts = live
            .hub
            .subscribe(subject::receipts("alt", "a"))
            .await
            .unwrap();
        hub_synced(&live).await;

        // 1. A short-lived session connects and exchanges its permitted traffic.
        let (hub, signed_exp) = hub_callout(&live, "a", &key, SESSION_SECS).await;
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        // `max_reconnects(0)` means no limit: allow the one reconnect attempt the outage must refuse.
        let session = async_nats::ConnectOptions::with_nkey(key.seed().unwrap())
            .custom_inbox_prefix(subject::inbox("a"))
            .max_reconnects(1)
            .event_callback(move |event| {
                let events_tx = events_tx.clone();
                async move {
                    let _ = events_tx.send(event);
                }
            })
            .connect(&live.url)
            .await
            .expect("the authorized session connects");
        // The deadline comes from the `exp` the callout actually signed, never from when `connect` returned.
        let now_inst = tokio::time::Instant::now();
        let expires_at = exp_deadline(
            signed_exp.load(Ordering::SeqCst),
            std::time::SystemTime::now(),
            now_inst,
        );
        let mut calls = session.subscribe(subject::rpc("alt", "a")).await.unwrap();
        Live::node_synced(&session, "a").await;
        exchange(&live, &session, &mut calls, &mut receipts)
            .await
            .expect("the session exchanges permitted traffic");

        // 2. Only the Hub's responder stops; the broker keeps running.
        hub.abort();
        assert!(hub.await.unwrap_err().is_cancelled());
        hub_synced(&live).await;

        // 5. The established session keeps its permitted traffic during the outage.
        exchange(&live, &session, &mut calls, &mut receipts)
            .await
            .expect("the established session outlives the callout outage");

        // 3 and 4. A fresh valid credential and an expired realtime grant are both refused.
        let (expired, _) = keys().mint_realtime_grant(
            NodeId::new(),
            std::net::Ipv4Addr::LOCALHOST.into(),
            "alt",
            chrono::Utc::now().timestamp() - REALTIME_GRANT_SECS - 60,
            None,
            None,
        );
        let (fresh, expired) = tokio::join!(
            connect_a(&live, &key),
            async_nats::ConnectOptions::with_token(expired).connect(&live.websocket_url),
        );
        assert!(
            fresh.is_err(),
            "a fresh credential connected without the callout"
        );
        assert!(
            expired.is_err(),
            "an expired grant connected without the callout"
        );

        // 5. Until it expires, the session still exchanges its traffic. The refusals wait out the broker's callout
        // timeout (2s), which leaves at least two seconds.
        assert!(
            tokio::time::Instant::now() + Duration::from_millis(500) < expires_at,
            "the callout outage left no time before the session's JWT expires"
        );
        exchange(&live, &session, &mut calls, &mut receipts)
            .await
            .expect("the session keeps its traffic until expiry");

        // 6. At expiry the broker disconnects the session, and its one reconnect is refused.
        let deadline = expires_at + Duration::from_secs(5);
        loop {
            let event = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("the broker disconnects the session at expiry")
                .unwrap();
            if matches!(event, async_nats::Event::Disconnected) {
                break;
            }
        }
        // A JWT's `exp` is whole seconds.
        assert!(
            tokio::time::Instant::now() + Duration::from_secs(1) >= expires_at,
            "the session ended before its JWT expired"
        );
        let refused = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Some(async_nats::Event::Connected) => return false,
                    Some(async_nats::Event::ClientError(
                        async_nats::ClientError::MaxReconnects,
                    ))
                    | Some(async_nats::Event::Closed)
                    | None => return true,
                    Some(_) => {}
                }
            }
        })
        .await
        .expect("the reconnect attempt ends");
        assert!(
            refused,
            "the expired session reconnected without the callout"
        );
        assert!(
            exchange(&live, &session, &mut calls, &mut receipts)
                .await
                .is_err(),
            "the expired session still exchanges traffic"
        );

        // 7. A new responder restores authorization.
        let (hub, _) = hub_callout(&live, "a", &key, LIFETIME_SECS).await;
        let restored = connect_a(&live, &key)
            .await
            .expect("a fresh credential connects once the callout is back");
        let mut calls = restored.subscribe(subject::rpc("alt", "a")).await.unwrap();
        Live::node_synced(&restored, "a").await;
        exchange(&live, &restored, &mut calls, &mut receipts)
            .await
            .expect("the restored session exchanges permitted traffic");
        hub.abort();
    }
}
