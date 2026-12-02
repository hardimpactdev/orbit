//! Private entry points for the PHP Gateway's admitted Conn provider work.
//! Only the Gateway's Unix listener supplies PhpIngress.
use crate::firewall_ingress::PhpIngress;
use laravel::{
    axum::{Extension, Json, extract::rejection::JsonRejection, http::StatusCode},
    crypt,
    routing::Routing,
    time::Timestamp,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Pairing, Receipt, RevocationError,
    http::{Conn, PairingRequest},
};

pub(in crate::families::conn_tasks) fn register(routing: &mut Routing) {
    routing.api(|router| {
        router.post("/v1/private/conn/launch/settle", super::launch::settlement);
        router.post("/v1/private/conn/pairing-create", pairing_create);
        router.post("/v1/private/conn/session-hold/link", hold_link);
        router.post("/v1/private/conn/session-hold/redeem", hold_redeem);
        router.post("/v1/private/conn/pairing-revoke", pairing_revoke);
        router.post(
            "/v1/private/conn/gateway-sessions-revoke",
            gateway_sessions_revoke,
        );
    });
}

type Body<T> = Result<Json<T>, JsonRejection>;
type Response = Result<Json<Value>, StatusCode>;

fn body<T>(input: Body<T>) -> Result<T, StatusCode> {
    input
        .map(|Json(input)| input)
        .map_err(|error| error.status())
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct PairingOwner {
    operation_id: i64,
    environment_id: i64,
    pairing_id: i64,
    caller_node_id: i64,
}

impl PairingOwner {
    fn valid(&self) -> bool {
        [
            self.operation_id,
            self.environment_id,
            self.pairing_id,
            self.caller_node_id,
        ]
        .into_iter()
        .all(|id| id > 0)
    }
}

#[derive(Deserialize)]
struct Registered {
    url: String,
    admin_session: String,
}

impl Registered {
    fn conn(&self) -> Result<Conn<'_>, StatusCode> {
        Conn::from_registration(&self.url, &self.admin_session)
            .ok_or(StatusCode::UNPROCESSABLE_ENTITY)
    }
}

#[derive(Deserialize)]
struct Issue {
    owner: PairingOwner,
    server: Registered,
    label: String,
    scopes: Vec<String>,
    session_ttl: String,
}

#[derive(Deserialize, Serialize)]
struct PrivateCredential {
    owner: PairingOwner,
    purpose: Purpose,
    registered_url: String,
    link_id: String,
    link_expires_at: String,
    credential: String,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Purpose {
    Pairing,
    HoldLink,
    HeldSession,
}

fn error(code: &'static str) -> Json<Value> {
    Json(json!({"error_code": code}))
}

async fn issue(input: Issue, purpose: Purpose) -> Response {
    if !input.owner.valid() || input.session_ttl != "until-revoked" {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    // Test the Gateway key before calling a provider that cannot replay a
    // created credential. The encrypted envelope binds the secret to its owner.
    crypt::encrypt_string("").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let conn = input.server.conn()?;
    let scopes: Vec<_> = input.scopes.iter().map(String::as_str).collect();
    let intent = PairingRequest {
        label: &input.label,
        scopes: &scopes,
        session_ttl: &input.session_ttl,
    };
    let link = match conn.pairing_create(&intent).await {
        Ok(link) => link,
        Err(failure) => return Ok(error(failure.code())),
    };
    let output = PrivateCredential {
        owner: input.owner,
        purpose,
        registered_url: input.server.url,
        link_id: link.id,
        link_expires_at: link.expires_at,
        credential: link.credential,
    };
    let ciphertext = match crypt::encrypt(&output) {
        Ok(ciphertext) => ciphertext,
        Err(_) => return Ok(error("conn.pairing_outcome_unknown")),
    };
    Ok(Json(json!({
        "backend": "issued",
        "pairing_id": output.owner.pairing_id,
        "pairing_link_id": output.link_id,
        "expires_at": output.link_expires_at,
        "private_result": ciphertext,
    })))
}

async fn pairing_create(
    Extension(_ingress): Extension<PhpIngress>,
    input: Body<Issue>,
) -> Response {
    issue(body(input)?, Purpose::Pairing).await
}

async fn hold_link(Extension(_ingress): Extension<PhpIngress>, input: Body<Issue>) -> Response {
    issue(body(input)?, Purpose::HoldLink).await
}

#[derive(Deserialize)]
struct Redeem {
    owner: PairingOwner,
    server: Registered,
    private_link: String,
}

async fn hold_redeem(Extension(_ingress): Extension<PhpIngress>, input: Body<Redeem>) -> Response {
    let input = body(input)?;
    let mut link: PrivateCredential =
        crypt::decrypt(&input.private_link).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    if !input.owner.valid()
        || input.owner != link.owner
        || link.purpose != Purpose::HoldLink
        || input.server.url != link.registered_url
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let held = match input.server.conn()?.session_hold(&link.credential).await {
        Ok(held) => held,
        Err(failure) => return Ok(error(failure.code())),
    };
    let expires_at = held.expires_at(Timestamp::now());
    link.purpose = Purpose::HeldSession;
    link.credential = held.access_token;
    match (expires_at, crypt::encrypt(&link)) {
        (Some(expires_at), Ok(ciphertext)) => Ok(Json(json!({
            "backend": "held",
            "pairing_id": link.owner.pairing_id,
            "pairing_link_id": link.link_id,
            "link_expires_at": link.link_expires_at,
            "session_expires_at": expires_at.to_string(),
            "private_result": ciphertext,
        }))),
        _ => Ok(error("conn.session_outcome_unknown")),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairingSelector {
    label: String,
    ip_address: String,
    issued_after: String,
    expires_at: String,
    delivered: bool,
    #[serde(default)]
    held: bool,
}

impl PairingSelector {
    fn view(&self) -> Result<Pairing<'_>, StatusCode> {
        let timestamp = |value: &str| {
            value
                .parse::<Timestamp>()
                .map(|at| at.as_millisecond())
                .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)
        };
        Ok(Pairing {
            label: &self.label,
            ip_address: &self.ip_address,
            issued_after_ms: timestamp(&self.issued_after)?,
            expires_at_ms: timestamp(&self.expires_at)?,
            delivered: self.delivered,
            held: self.held,
        })
    }
}

#[derive(Deserialize)]
struct Revoke {
    server: Registered,
    pairings: Vec<PairingSelector>,
    links: Vec<String>,
}

fn revocation_code(failure: RevocationError) -> &'static str {
    match failure {
        RevocationError::Failed => "conn.revocation_failed",
        RevocationError::Unmatched => "conn.revocation_unmatched",
    }
}

fn capture(receipt: Receipt) -> Value {
    let mut data = json!({
        "valid": receipt.error.is_none(),
        "completed": receipt.completed,
        "revoked": receipt.revoked,
    });
    if receipt.error == Some(RevocationError::Unmatched) {
        data["error_code"] = json!(revocation_code(RevocationError::Unmatched));
    }
    data
}

async fn pairing_revoke(
    Extension(_ingress): Extension<PhpIngress>,
    input: Body<Revoke>,
) -> Response {
    let input = body(input)?;
    let pairings = input
        .pairings
        .iter()
        .map(PairingSelector::view)
        .collect::<Result<Vec<_>, _>>()?;
    let links: Vec<_> = input.links.iter().map(String::as_str).collect();
    Ok(
        match input.server.conn()?.pairing_revoke(&pairings, &links).await {
            Ok((sessions, links)) => {
                Json(json!({"session_receipt": capture(sessions), "link_receipt": capture(links)}))
            }
            Err(failure) => error(revocation_code(failure)),
        },
    )
}

#[derive(Deserialize)]
struct Cleanup {
    server: Registered,
    revision: i64,
    labels: Vec<String>,
}

async fn gateway_sessions_revoke(
    Extension(_ingress): Extension<PhpIngress>,
    input: Body<Cleanup>,
) -> Response {
    let input = body(input)?;
    if input.revision <= 0 || input.labels != ["Orbit Gateway"] {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let labels: Vec<_> = input.labels.iter().map(String::as_str).collect();
    Ok(
        match input.server.conn()?.gateway_sessions_revoke(&labels).await {
            Ok(sessions) if sessions.error.is_none() => Json(json!({
                "revision": input.revision,
                "backend": "revoked",
                "revoked_sessions": sessions.revoked,
            })),
            _ => error("conn.revocation_failed"),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn private_hold_link_rejects_another_owner_or_origin() {
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(|config, _| {
                config.app.key = Some(crypt::Encrypter::generate_key(crypt::Cipher::Aes256Cbc));
            })
            .create();
        app.scope(async || {
            let origin = "http://127.0.0.1:1";
            let owner = |id| PairingOwner {
                operation_id: id,
                environment_id: 17,
                pairing_id: 18,
                caller_node_id: 19,
            };
            let private_link = crypt::encrypt(&PrivateCredential {
                owner: owner(16),
                purpose: Purpose::HoldLink,
                registered_url: origin.into(),
                link_id: "fixture-pairing".into(),
                link_expires_at: "2030-01-01T00:00:00Z".into(),
                credential: "fixture-secret".into(),
            })
            .unwrap();
            assert!(!private_link.contains("fixture-secret"));
            for (id, url) in [(20, origin), (16, "http://127.0.0.1:2")] {
                let input = Redeem {
                    owner: owner(id),
                    server: Registered {
                        url: url.into(),
                        admin_session: "fixture-admin".into(),
                    },
                    private_link: private_link.clone(),
                };
                let response = hold_redeem(
                    Extension(PhpIngress {
                        fingerprint: None,
                        swamp: None,
                    }),
                    Ok(Json(input)),
                )
                .await;
                assert_eq!(response.err(), Some(StatusCode::UNPROCESSABLE_ENTITY));
            }
        })
        .await;
    }
}
