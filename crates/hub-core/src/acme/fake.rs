//! An ACME authority and a DNS provider on loopback, for tests. The authority reads the challenge record of the provider and
//! checks it against the account's key, as a real one does.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, head, post},
};
use chrono::{DateTime, TimeDelta, Utc};
use data_encoding::BASE64URL_NOPAD;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, IsCa, Issuer, KeyPair,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::Endpoints;

/// A TXT record of the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub name: String,
    pub content: String,
    pub comment: Option<String>,
}

/// What the two servers hold and how they behave.
pub struct Inner {
    /// The zones each token reaches, as name and ID.
    pub tokens: BTreeMap<String, Vec<(String, String)>>,
    pub records: BTreeMap<String, Record>,
    /// Every record that was ever made.
    pub made: Vec<Record>,
    /// The provider refuses to make a record.
    pub refuses_records: bool,
    /// The authority does not accept the proofs it finds.
    pub refuses_proofs: bool,
    /// How long ago a new certificate began and how long it still lasts.
    pub dates: (TimeDelta, TimeDelta),
    /// How many certificates were issued.
    pub issued: usize,
    pub accounts: usize,
    thumbprint: String,
    orders: Vec<Order>,
    next: usize,
}

struct Order {
    domain: String,
    proved: Option<bool>,
    chain: Option<String>,
}

pub struct World {
    pub endpoints: Endpoints,
    /// The authority's certificate (PEM).
    pub root: String,
    issuer: Issuer<'static, KeyPair>,
    inner: Mutex<Inner>,
    listener: Mutex<Option<std::net::TcpListener>>,
}

impl World {
    /// A world whose one token `token` reaches the zone `zone`. It answers after [`World::serve`].
    pub fn new(token: &str, zone: &str) -> Arc<Self> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        listener.set_nonblocking(true).expect("a tokio listener");
        let origin = format!("http://{}", listener.local_addr().expect("an address"));
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().expect("an authority key");
        let root = params.self_signed(&key).expect("an authority").pem();
        Arc::new(Self {
            endpoints: Endpoints {
                directory: format!("{origin}/directory"),
                cloudflare: format!("{origin}/dns"),
                propagation: Duration::ZERO,
                poll: Duration::from_millis(10),
            },
            root,
            issuer: Issuer::new(params, key),
            inner: Mutex::new(Inner {
                tokens: BTreeMap::from([(token.into(), vec![(zone.into(), "zone1".into())])]),
                records: BTreeMap::new(),
                made: Vec::new(),
                refuses_records: false,
                refuses_proofs: false,
                dates: (TimeDelta::hours(1), TimeDelta::days(90)),
                issued: 0,
                accounts: 0,
                thumbprint: String::new(),
                orders: Vec::new(),
                next: 0,
            }),
            listener: Mutex::new(Some(listener)),
        })
    }

    pub fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("the fake world")
    }

    /// Answers from now on, in the current runtime.
    pub fn serve(self: &Arc<Self>) {
        let listener = self.listener.lock().expect("the listener").take();
        let listener = tokio::net::TcpListener::from_std(listener.expect("serves once"))
            .expect("a tokio listener");
        let router = Router::new()
            .route("/directory", get(directory))
            .route("/nonce", head(async || ([("replay-nonce", "n")], "")))
            .route("/account", post(account))
            .route("/orders", post(new_order))
            .route("/orders/{id}", post(order))
            .route("/orders/{id}/authorization", post(authorization))
            .route("/orders/{id}/challenge", post(challenge))
            .route("/orders/{id}/finalize", post(finalize))
            .route("/orders/{id}/certificate", post(certificate))
            .route("/dns/zones", get(zones))
            .route("/dns/zones/{zone}/dns_records", get(records).post(make))
            .route("/dns/zones/{zone}/dns_records/{id}", delete(remove))
            .with_state(Arc::clone(self));
        tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("the fake world serves");
        });
    }

    fn url(&self, path: &str) -> String {
        self.endpoints.directory.replace("/directory", path)
    }

    fn order_body(&self, id: usize, order: &Order) -> Value {
        let status = match (order.proved, &order.chain) {
            (None, _) => "pending",
            (Some(false), _) => "invalid",
            (Some(true), None) => "ready",
            (Some(true), Some(_)) => "valid",
        };
        json!({
            "status": status,
            "identifiers": [{"type": "dns", "value": order.domain}],
            "authorizations": [self.url(&format!("/orders/{id}/authorization"))],
            "finalize": self.url(&format!("/orders/{id}/finalize")),
            "certificate": order.chain.as_ref().map(|_| self.url(&format!("/orders/{id}/certificate"))),
        })
    }

    fn challenge_body(&self, id: usize, order: &Order) -> Value {
        let mut body = json!({
            "type": "dns-01",
            "url": self.url(&format!("/orders/{id}/challenge")),
            "token": format!("token{id}"),
            "status": status_of(order),
        });
        if order.proved == Some(false) {
            body["error"] = json!({
                "type": "urn:ietf:params:acme:error:unauthorized",
                "detail": format!("No valid TXT record found at _acme-challenge.{}", order.domain),
                "status": 403,
            });
        }
        body
    }
}

fn status_of(order: &Order) -> &'static str {
    match order.proved {
        None => "pending",
        Some(true) => "valid",
        Some(false) => "invalid",
    }
}

type Shared = State<Arc<World>>;

/// The JSON of `part` (`protected` or `payload`) of a signed request.
fn part(body: &Bytes, part: &str) -> Value {
    let body: Value = serde_json::from_slice(body).expect("a signed request");
    let text = body[part].as_str().expect("an encoded part");
    let bytes = BASE64URL_NOPAD.decode(text.as_bytes()).expect("base64url");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

fn reply(status: StatusCode, location: Option<String>, body: impl IntoResponse) -> Response {
    let mut response = (status, [("replay-nonce", "n")], body).into_response();
    if let Some(location) = location {
        let location = location.parse().expect("a location");
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

async fn directory(State(world): Shared) -> Json<Value> {
    Json(json!({
        "newNonce": world.url("/nonce"),
        "newAccount": world.url("/account"),
        "newOrder": world.url("/orders"),
    }))
}

async fn account(State(world): Shared, body: Bytes) -> Response {
    let jwk = part(&body, "protected")["jwk"].take();
    let member = |name: &str| jwk[name].as_str().expect("a P-256 key").to_owned();
    // RFC 7638: the required members in this order, without spaces.
    let canonical = format!(
        r#"{{"crv":"{}","kty":"{}","x":"{}","y":"{}"}}"#,
        member("crv"),
        member("kty"),
        member("x"),
        member("y")
    );
    let mut inner = world.inner();
    inner.thumbprint = BASE64URL_NOPAD.encode(&Sha256::digest(canonical));
    inner.accounts += 1;
    let location = world.url("/account/1");
    reply(
        StatusCode::CREATED,
        Some(location),
        Json(json!({"status": "valid"})),
    )
}

async fn new_order(State(world): Shared, body: Bytes) -> Response {
    let asked = part(&body, "payload");
    let names = asked["identifiers"].as_array().expect("identifiers");
    assert_eq!(names.len(), 1, "one certificate is for one name");
    let order = Order {
        domain: names[0]["value"].as_str().expect("a name").to_owned(),
        proved: None,
        chain: None,
    };
    let mut inner = world.inner();
    let id = inner.orders.len();
    let answer = world.order_body(id, &order);
    inner.orders.push(order);
    let location = world.url(&format!("/orders/{id}"));
    reply(StatusCode::CREATED, Some(location), Json(answer))
}

async fn order(State(world): Shared, Path(id): Path<usize>) -> Response {
    let inner = world.inner();
    let body = world.order_body(id, &inner.orders[id]);
    reply(StatusCode::OK, None, Json(body))
}

async fn authorization(State(world): Shared, Path(id): Path<usize>) -> Response {
    let inner = world.inner();
    let order = &inner.orders[id];
    let body = json!({
        "identifier": {"type": "dns", "value": order.domain},
        "status": status_of(order),
        "challenges": [world.challenge_body(id, order)],
    });
    reply(StatusCode::OK, None, Json(body))
}

async fn challenge(State(world): Shared, Path(id): Path<usize>) -> Response {
    let mut inner = world.inner();
    let proof = format!("token{id}.{}", inner.thumbprint);
    let wanted = format!("\"{}\"", BASE64URL_NOPAD.encode(&Sha256::digest(proof)));
    let name = format!("_acme-challenge.{}", inner.orders[id].domain);
    let mut found = inner.records.values().filter(|record| record.name == name);
    let proved = !inner.refuses_proofs && found.any(|record| record.content == wanted);
    inner.orders[id].proved = Some(proved);
    let body = world.challenge_body(id, &inner.orders[id]);
    reply(StatusCode::OK, None, Json(body))
}

async fn finalize(State(world): Shared, Path(id): Path<usize>, body: Bytes) -> Response {
    let request = part(&body, "payload")["csr"].take();
    let request = request.as_str().expect("a certificate request");
    let request = BASE64URL_NOPAD
        .decode(request.as_bytes())
        .expect("base64url");
    let mut request =
        CertificateSigningRequestParams::from_der(&request.into()).expect("a certificate request");
    let mut inner = world.inner();
    let time = |at: DateTime<Utc>| {
        time::OffsetDateTime::from_unix_timestamp(at.timestamp()).expect("a date")
    };
    let now = Utc::now();
    request.params.not_before = time(now - inner.dates.0);
    request.params.not_after = time(now + inner.dates.1);
    let leaf = request.signed_by(&world.issuer).expect("a certificate");
    inner.issued += 1;
    inner.orders[id].chain = Some(format!("{}{}", leaf.pem(), world.root));
    let body = world.order_body(id, &inner.orders[id]);
    reply(StatusCode::OK, None, Json(body))
}

async fn certificate(State(world): Shared, Path(id): Path<usize>) -> Response {
    let chain = world.inner().orders[id].chain.clone();
    reply(StatusCode::OK, None, chain.expect("an issued certificate"))
}

fn token(headers: &HeaderMap) -> &str {
    let value = headers[header::AUTHORIZATION].to_str().expect("a token");
    value.strip_prefix("Bearer ").expect("a bearer token")
}

/// Whether the token may write in the zone with this ID.
fn reaches(inner: &Inner, headers: &HeaderMap, zone: &str) -> bool {
    let zones = inner.tokens.get(token(headers));
    zones.is_some_and(|zones| zones.iter().any(|(_, id)| id == zone))
}

async fn zones(State(world): Shared, headers: HeaderMap) -> Response {
    match world.inner().tokens.get(token(&headers)) {
        Some(zones) => {
            let zones: Vec<_> = zones
                .iter()
                .map(|(name, id)| json!({"id": id, "name": name}))
                .collect();
            Json(json!({"success": true, "result": zones})).into_response()
        }
        None => StatusCode::FORBIDDEN.into_response(),
    }
}

async fn records(
    State(world): Shared,
    Path(zone): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let inner = world.inner();
    if !reaches(&inner, &headers, &zone) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let found = inner
        .records
        .iter()
        .filter(|(_, record)| record.name == query["name"])
        .map(|(id, record)| json!({"id": id, "name": record.name, "comment": record.comment}));
    Json(json!({"success": true, "result": found.collect::<Vec<_>>()})).into_response()
}

async fn make(
    State(world): Shared,
    Path(zone): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut inner = world.inner();
    if inner.refuses_records || !reaches(&inner, &headers, &zone) {
        return StatusCode::FORBIDDEN.into_response();
    }
    assert_eq!(body["type"], "TXT");
    let text = |name: &str| body[name].as_str().map(str::to_owned);
    let record = Record {
        name: text("name").expect("a name"),
        content: text("content").expect("a content"),
        comment: text("comment"),
    };
    inner.next += 1;
    let id = format!("record{}", inner.next);
    inner.made.push(record.clone());
    let answer = json!({"id": id, "name": record.name, "comment": record.comment});
    inner.records.insert(id, record);
    Json(json!({"success": true, "result": answer})).into_response()
}

async fn remove(
    State(world): Shared,
    Path((zone, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let mut inner = world.inner();
    if !reaches(&inner, &headers, &zone) || inner.records.remove(&id).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(json!({"success": true, "result": {"id": id}})).into_response()
}
