use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use laravel::{
    axum::{
        Extension,
        body::Bytes,
        extract::ConnectInfo,
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    db::AnyTransaction,
    routing::Routing,
};
use orbit_nats::machine::NodeCapabilities;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    activity_http::{self, Answer, error, gateway_db},
    engine, firewall,
    firewall_ingress::PhpIngress,
};

const KIND: &str = "database_server.create";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/database-servers", admit);
    });
}

async fn admit(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    raw: Bytes,
) -> Response {
    let request = activity_http::request_id(&headers);
    activity_http::gateway_response(KIND, &request, async {
        if let Some(denied) = authorize(peer).await? {
            return Ok(denied);
        }
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = replay(&mut tx, KIND, &headers, &ingress, &request).await? {
            return Ok(answer);
        }
        let input = match parse::<Input>(&raw).and_then(Input::validate) {
            Ok(input) => input,
            Err(answer) => return Ok(answer),
        };
        let Some(node) = tx.query("select name, status, platform, wireguard_ip, lan_ip from nodes where id=?")
            .bind(input.node_id).select_one_as::<Node>().await? else {
            return Ok(invalid("node_id", "The selected node id is invalid."));
        };
        if let Some(answer) = node.check() {
            return Ok(answer);
        }
        if let Some(server) = server(&mut tx, &input.slug).await? {
            return Ok(if server.status == "removing" {
                reject(StatusCode::CONFLICT, "database.server_removing", "The server has an unfinished removal intent.")
            } else if server.node_id != input.node_id || server.driver != input.driver
                || server.tag != input.tag || server.port != i64::from(input.port) {
                reject(StatusCode::CONFLICT, "database.server_slug_conflict", &format!(
                    "Database server [{}] already exists with a different Node, driver, tag or port.", input.slug))
            } else {
                outside_scope()
            });
        }
        if input.driver != "redis" || input.tag != "8.1" {
            return Ok(outside_scope());
        }
        let ports = tx.query(r"select p.name, port.value as mapping from processes p, json_each(p.runtime_config, '$.ports') port
             where p.runtime='docker' and port.type='text' and (
               (p.owner_type='App\Models\Node' and p.owner_id=?) or
               (p.owner_type in ('App\Models\Instance','instance') and p.owner_id in (select id from instances where node_id=?))
             )")
            .bind(input.node_id).bind(input.node_id).select_as::<PublishedPort>().await?;
        if let Some(process) = ports.into_iter().find(|row| published_port(&row.mapping) == Some(input.port)) {
            return Ok(reject(StatusCode::CONFLICT, "database.server_port_in_use", &format!(
                "Process [{}] on Node [{}] already publishes port {}.", process.name, node.name, input.port)));
        }
        tx.commit().await?;
        Ok(blocked(input.node_id,
            &["docker.image.ensure", "docker.volume.ensure", "file.ensure", "docker.container.ensure", "docker.container.read", "valkey.endpoint.read"],
            "sealed volume ACL installation and the bound Valkey container profile and login proof").await)
    }.await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    slug: String,
    node_id: i64,
    #[serde(default = "mysql")]
    driver: String,
    #[serde(default, deserialize_with = "present")]
    tag: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    port: Option<Value>,
}

fn present<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(input).map(Some)
}

fn mysql() -> String {
    "mysql".into()
}

struct Create {
    slug: String,
    node_id: i64,
    driver: String,
    tag: String,
    port: u16,
}

impl Input {
    fn validate(self) -> Result<Create, Answer> {
        if self.slug.len() > 63
            || !self.slug.split('-').all(|segment| {
                !segment.is_empty()
                    && segment
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            })
        {
            return Err(invalid("slug", "The slug format is invalid."));
        }
        if self.node_id < 1 {
            return Err(invalid("node_id", "The node id field must be at least 1."));
        }
        let (tag, port) = match self.driver.as_str() {
            "mysql" => ("8.4", 3306),
            "pgsql" => ("18", 5432),
            "redis" => ("8.1", 6379),
            _ => return Err(invalid("driver", "The selected driver is invalid.")),
        };
        let tag = match self.tag {
            None => tag.to_owned(),
            Some(Value::String(tag)) if valid_tag(&tag, &self.driver) => tag,
            _ => return Err(invalid("tag", "The tag format is invalid.")),
        };
        let port = if let Some(value) = self.port {
            value
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or_else(|| {
                    invalid(
                        "port",
                        "The port field must be an integer between 1 and 65535.",
                    )
                })?
        } else {
            port
        };
        Ok(Create {
            slug: self.slug,
            node_id: self.node_id,
            driver: self.driver,
            tag,
            port,
        })
    }
}

fn valid_tag(tag: &str, driver: &str) -> bool {
    if tag.len() > 128
        || !tag
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        || !tag
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return false;
    }
    if driver != "pgsql" {
        return true;
    }
    let (version, suffix) = tag.split_once('-').unwrap_or((tag, "0"));
    let mut parts = version.split('.');
    parts.next() == Some("18")
        && parts.all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
        && suffix
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
}

#[derive(laravel::db::FromRow)]
struct PublishedPort {
    name: String,
    mapping: String,
}

fn published_port(spec: &str) -> Option<u16> {
    fn port(value: &str) -> Option<u16> {
        let value = value.trim().trim_start_matches('+');
        if value.starts_with('0') {
            return None;
        }
        value.parse::<u16>().ok().filter(|n| *n > 0)
    }
    let spec = spec.split('/').next()?;
    let (binding, container) = spec.rsplit_once(':')?;
    port(container)?;
    port(binding.rsplit(':').next()?)
}

#[derive(laravel::db::FromRow)]
struct Node {
    name: String,
    status: String,
    platform: String,
    wireguard_ip: Option<String>,
    lan_ip: Option<String>,
}

impl Node {
    fn check(&self) -> Option<Answer> {
        let wireguard = self.wireguard_ip.as_deref().unwrap_or_default();
        if self.platform != "linux" {
            return Some(reject(
                StatusCode::UNPROCESSABLE_ENTITY,
                "process.platform_unsupported",
                &format!(
                    "Processes are not supported on [{}] nodes yet.",
                    self.platform
                ),
            ));
        }
        if self.status != "active" || wireguard.is_empty() {
            return Some(reject(
                StatusCode::UNPROCESSABLE_ENTITY,
                "process.target_inactive",
                &format!("Node [{}] is not active.", self.name),
            ));
        }
        if !private_ipv4(wireguard)
            || self
                .lan_ip
                .as_deref()
                .is_some_and(|ip| !ip.trim().is_empty() && !private_ipv4(ip))
        {
            return Some(invalid(
                "node_id",
                "Database publication requires private IPv4 addresses.",
            ));
        }
        None
    }
}

fn private_ipv4(address: &str) -> bool {
    address.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_private())
}

pub(super) async fn authorize(peer: SocketAddr) -> laravel::Result<Option<Answer>> {
    match activity_http::active_peer(peer).await? {
        Ok(caller) => activity_http::gateway_access(&caller).await,
        Err(answer) => Ok(Some(answer)),
    }
}

pub(super) fn parse<T: for<'de> Deserialize<'de>>(raw: &[u8]) -> Result<T, Answer> {
    let raw = if raw.iter().all(u8::is_ascii_whitespace) {
        b"{}"
    } else {
        raw
    };
    if raw.iter().copied().find(|c| !c.is_ascii_whitespace()) != Some(b'{') {
        return Err(invalid(
            "body",
            "The request body must be a valid JSON object.",
        ));
    }
    serde_json::from_slice(raw).map_err(|failure| {
        let description = failure.to_string();
        let message = if description.starts_with("duplicate field") {
            "The request body contains duplicate top-level keys."
        } else if description.starts_with("unknown field") {
            "The request body contains unsupported top-level keys."
        } else if failure.is_data() {
            "The request body contains missing or invalid fields."
        } else {
            "The request body must be a valid JSON object."
        };
        invalid("body", message)
    })
}

pub(super) fn reject(status: StatusCode, code: &'static str, message: &str) -> Answer {
    error(status, code, message, json!({}))
}

pub(super) fn invalid(field: &str, message: &str) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({(field): [message]}),
    )
}

pub(super) fn missing() -> Answer {
    reject(StatusCode::NOT_FOUND, "http.404", "Resource not found.")
}

pub(super) fn outside_scope() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "database.candidate_scope_unavailable",
        "This request is outside the database candidate scope.",
    )
}

pub(super) async fn blocked(node: i64, actions: &[&str], contract: &str) -> Answer {
    let report = tokio::time::timeout(Duration::from_secs(2), engine::node_report(node))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|row| serde_json::from_value::<NodeCapabilities>(row).ok());
    let missing_actions: Vec<_> = actions
        .iter()
        .copied()
        .filter(|action| {
            !report.as_ref().is_some_and(|report| {
                report.actions.iter().any(|entry| entry == action)
                    && report.node_targets.iter().any(|entry| entry == action)
            })
        })
        .collect();
    error(
        StatusCode::CONFLICT,
        "database.executor_unavailable",
        "The Node does not have a supported database execution contract.",
        json!({"required_contract": contract, "unconfirmed_actions": missing_actions}),
    )
}

pub(super) fn key<'a>(
    headers: &'a HeaderMap,
    ingress: &'a PhpIngress,
) -> Option<(&'a str, &'a str)> {
    headers
        .get("idempotency-key")
        .and_then(|header| header.to_str().ok())
        .zip(ingress.fingerprint.as_deref())
}

#[derive(laravel::db::FromRow)]
struct Replay {
    id: i64,
    fingerprint: Option<String>,
}

pub(super) async fn replay(
    tx: &mut AnyTransaction<'_>,
    kind: &str,
    headers: &HeaderMap,
    ingress: &PhpIngress,
    request: &str,
) -> laravel::Result<Option<Answer>> {
    if headers.contains_key("idempotency-key") {
        let keys = headers.get_all("idempotency-key");
        if keys.iter().count() != 1
            || !key(headers, ingress).is_some_and(|(key, _)| {
                (1..=128).contains(&key.len())
                    && key
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
            })
        {
            return Ok(Some(invalid(
                "Idempotency-Key",
                "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
            )));
        }
    }
    let Some((key, digest)) = key(headers, ingress) else {
        return Ok(None);
    };
    let existing = tx.query("select id, idempotency_fingerprint as fingerprint from operations where kind=? and idempotency_key=?
        union all select operation_id as id, fingerprint from operation_idempotency_aliases where kind=? and key=? limit 1")
        .bind(kind).bind(key).bind(kind).bind(key).select_one_as::<Replay>().await?;
    match existing {
        None => Ok(None),
        Some(row) if row.fingerprint.as_deref() == Some(digest) => Ok(Some(accepted(
            firewall::operation_data(tx, row.id, false).await?,
            request,
        ))),
        Some(_) => Ok(Some(reject(
            StatusCode::CONFLICT,
            "operation.idempotency_conflict",
            "This operation kind already has the Idempotency-Key with another target or input.",
        ))),
    }
}

pub(super) fn accepted(data: Value, request: &str) -> Answer {
    (
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request}}),
        None,
    )
}

#[derive(laravel::db::FromRow)]
pub(super) struct Server {
    pub id: i64,
    pub node_id: i64,
    pub process_id: Option<i64>,
    pub driver: String,
    pub status: String,
    pub default_open: Option<bool>,
    tag: String,
    port: i64,
}

pub(super) async fn server(
    tx: &mut AnyTransaction<'_>,
    slug: &str,
) -> laravel::Result<Option<Server>> {
    tx.query("select id, node_id, process_id, driver, status, default_open, tag, port from database_servers where slug=?")
        .bind(slug).select_one_as::<Server>().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_create_shape_and_valkey_defaults() {
        let input = parse::<Input>(br#"{"slug":"cache-1","node_id":1,"driver":"redis"}"#)
            .unwrap()
            .validate()
            .unwrap();
        assert_eq!((input.tag.as_str(), input.port), ("8.1", 6379));
        assert!(parse::<Input>(br#"{"slug":"cache","node_id":1,"node_id":2}"#).is_err());
        assert!(parse::<Input>(br#"["cache",1]"#).is_err());
        assert!(parse::<Input>(br#"{"slug":"cache","node_id":"1"}"#).is_err());
        assert!(
            parse::<Input>(br#"{"slug":"cache","node_id":1,"port":"6379"}"#)
                .unwrap()
                .validate()
                .is_err()
        );
        assert!(valid_tag("18.2-alpine", "pgsql"));
        assert!(!valid_tag("18.2-", "pgsql"));
        assert_eq!(published_port("[::1]:16379:6379/tcp"), Some(16379));
        assert_eq!(published_port("16379:6379"), Some(16379));
        assert_eq!(published_port("6379"), None);
        assert!(private_ipv4("10.45.0.2"));
        assert!(!private_ipv4("100.64.0.1"));
    }
}
