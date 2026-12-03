use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Map, Value, json};

use super::Environment;
use crate::activity_http::{Answer, error};

pub(super) struct Selection {
    node: i64,
    address: Option<String>,
    pairing: Option<i64>,
}

pub(super) struct Admission<'a> {
    pub(super) environment: &'a Environment,
    pub(super) caller: i64,
    pub(super) gateway: i64,
    pub(super) key: Option<&'a str>,
    pub(super) fingerprint: Option<&'a str>,
}

#[derive(laravel::db::FromRow)]
struct Node {
    id: i64,
    wireguard_ip: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Pairing {
    id: i64,
    client_label: String,
    held: bool,
    revoked: bool,
    withdrawn: bool,
    delivered: bool,
    pairing_link_id: Option<String>,
    issued: String,
    created: String,
    expires: Option<String>,
}

impl Selection {
    pub(super) async fn validate(
        tx: &mut AnyTransaction<'_>,
        fields: &Value,
        caller: i64,
    ) -> laravel::Result<Result<Self, Answer>> {
        let mut errors = Map::new();
        let node = match fields.get("node_id") {
            None => Some(caller),
            Some(value) => integer(value).or_else(|| {
                errors.insert(
                    "node_id".into(),
                    json!(["The node id field must be an integer."]),
                );
                None
            }),
        };
        let node = if let Some(id) = node {
            tx.query("select id, wireguard_ip from nodes where id = ?")
                .bind(id)
                .select_one_as::<Node>()
                .await?
        } else {
            None
        };
        if node.is_none() && !errors.contains_key("node_id") {
            errors.insert(
                "node_id".into(),
                json!(["The selected node id is invalid."]),
            );
        }
        let pairing = fields
            .get("pairing_id")
            .and_then(|value| match integer(value) {
                Some(id) if id >= 1 => Some(id),
                Some(_) => {
                    errors.insert(
                        "pairing_id".into(),
                        json!(["The pairing id field must be at least 1."]),
                    );
                    None
                }
                None => {
                    errors.insert(
                        "pairing_id".into(),
                        json!(["The pairing id field must be an integer."]),
                    );
                    None
                }
            });
        if !errors.is_empty() {
            return Ok(Err(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                Value::Object(errors),
            )));
        }
        let node = node.expect("validation requires a Node");
        Ok(Ok(Self {
            node: node.id,
            address: node.wireguard_ip,
            pairing,
        }))
    }

    pub(super) async fn stage(
        self,
        tx: &mut AnyTransaction<'_>,
        request: Admission<'_>,
    ) -> laravel::Result<Result<i64, Answer>> {
        let environment = request.environment;
        if !environment.admin_active {
            return Ok(Err(super::conflict(
                "conn.session_expired",
                "The Gateway admin session has expired.",
            )));
        }
        let all = tx
            .query(
                "select id, client_label, held, revoked_at is not null as revoked,
          withdrawn_at is not null as withdrawn, credential is null as delivered, pairing_link_id,
          strftime('%Y-%m-%dT%H:%M:%f', coalesce(issue_started_at, created_at)) || '000Z' as issued,
          strftime('%Y-%m-%dT%H:%M:%f', created_at) || '000Z' as created,
          strftime('%Y-%m-%dT%H:%M:%f', expires_at) || '000Z' as expires
          from conn_pairings where node_id = ? and conn_environment_id = ? order by id",
            )
            .bind(self.node)
            .bind(environment.id)
            .select_as::<Pairing>()
            .await?;
        if self
            .pairing
            .is_some_and(|id| !all.iter().any(|pair| pair.id == id))
        {
            return Ok(Err(super::super::missing()));
        }
        let selected = all
            .iter()
            .filter(|pair| match self.pairing {
                Some(id) => pair.id == id,
                None => !pair.held && !pair.revoked,
            })
            .collect::<Vec<_>>();
        let mut pairings = Vec::new();
        let mut holding = Vec::new();
        let mut links = Vec::new();
        let now = crate::engine::now();
        for pair in &selected {
            if let Some(expires) = &pair.expires
                && !pair.held
                && all.iter().any(|other| {
                    other.id != pair.id
                        && !other.held
                        && other.expires.as_ref().is_some_and(|other_expires| {
                            pair.issued <= *other_expires && other.issued <= *expires
                        })
                })
            {
                return Ok(Err(super::conflict(
                    "conn.revocation_ambiguous",
                    "Pairing issue windows overlap for this Node and environment; no sessions were revoked.",
                )));
            }
            let mut withdrawn = pair.withdrawn;
            if pair.held && !pair.revoked {
                tx.query("update conn_pairings set session = null, withdrawn_at = coalesce(withdrawn_at, ?), updated_at = ? where id = ?")
                    .bind(&now).bind(&now).bind(pair.id).statement().await?;
                withdrawn = true;
                if tx.query("select 1 from operations where kind = 'conn.session_hold' and target_type = 'conn_pairing'
                    and target_id = ? and status not in ('succeeded','failed','cancelled','interrupted') limit 1")
                    .bind(pair.id).scalar::<i64>().await?.is_some()
                {
                    holding.push(pair.id);
                }
            }
            if pair.expires.is_some() || (pair.held && withdrawn) {
                let mut selector = json!({
                    "id": pair.id, "label": pair.client_label, "ipAddress": self.address,
                    "issuedAfter": pair.issued, "expiresAt": pair.expires.as_ref().unwrap_or(&pair.created),
                    "delivered": pair.delivered,
                });
                if pair.held {
                    selector["held"] = json!(true);
                }
                pairings.push(selector);
            }
            if let Some(link) = pair
                .pairing_link_id
                .as_ref()
                .filter(|link| !link.is_empty() && *link != "0")
            {
                links.push(link);
            }
        }
        let Some(socket) = std::env::var("ORBIT_RUST_ENGINE_SOCKET")
            .ok()
            .filter(|value| value.starts_with('/'))
        else {
            return Ok(Err(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "conn.gateway_unavailable",
                "The Gateway could not reach the handler for this family.",
                json!({}),
            )));
        };
        let input = json!({
            "conn_environment_id": environment.id, "subject_node_id": self.node, "caller_node_id": request.caller,
            "pairing_ids": selected.iter().map(|pair| pair.id).collect::<Vec<_>>(),
            "pairing_links": selected.iter().map(|pair| &pair.pairing_link_id).collect::<Vec<_>>(),
            "holding_pairing_ids": holding,
            "intent": {"url": environment.url, "labels": [], "pairings": pairings, "links": links},
            "execution_secrets": {"admin_session": {"vault": "orbit-control-inputs", "key": format!("conn-pairing-revoke-{}", uuid::Uuid::new_v4())}},
        });
        super::super::provider::Operation {
            kind: "conn.pairing_revoke",
            target_type: "conn_pairing_node",
            target_id: self.node,
            gateway: request.gateway,
            input,
            key: request.key,
            fingerprint: request.fingerprint,
            lock: Some(format!("conn_environment:{}", environment.id)),
            socket: &socket,
            admin_snapshot: &environment.admin_session,
        }
        .stage(tx)
        .await
    }
}

fn integer(value: &Value) -> Option<i64> {
    if let Some(integer) = value.as_i64() {
        return Some(integer);
    }
    let text = value.as_str()?.trim();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    text.parse().ok()
}
