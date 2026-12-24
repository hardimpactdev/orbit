//! UpCloud API 1.3 client for the Public & Utility Firewall.
//! Errors omit credentials, provider messages and response bodies.

use std::{
    net::{Ipv4Addr, Ipv6Addr},
    num::NonZeroU16,
    str::FromStr,
    sync::LazyLock,
    time::Duration,
};

use reqwest::{Client, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::{Uuid, Variant, Version};

/// Fetches the inner server object, checking its UUID against the requested server.
///
/// # Errors
/// Returns an error for invalid input, transport failure or an unexpected response.
pub async fn get_server(token: &str, uuid: &str) -> Result<Value, String> {
    let response = request(token, uuid, "", None, StatusCode::OK).await?;
    read_server(response, uuid).await
}

/// Returns the complete provider rule list in evaluation order, including one-based positions.
///
/// # Errors
/// An explicit empty list is valid. Invalid responses and failed requests return an error.
pub async fn get_rules(token: &str, uuid: &str) -> Result<Vec<Value>, String> {
    let response = request(token, uuid, "/firewall_rule", None, StatusCode::OK).await?;
    let chain: Chain = read_json(response).await?;
    let rules = chain.firewall_rules.firewall_rule;
    validate_rules(&rules, true)?;
    Ok(rules)
}

/// Replaces the entire chain in one PUT. Supply 1–1000 rules in evaluation order.
/// A complete list from [`get_rules`] is also accepted for restoring a snapshot.
///
/// # Errors
/// Rejects empty or malformed chains before sending. A failed request can have an
/// uncertain outcome, so read back the chain before retrying.
pub async fn replace_rules(token: &str, uuid: &str, rules: &[Value]) -> Result<(), String> {
    validate_rules(rules, false)?;
    let mut body = json!({"firewall_rules": {"firewall_rule": rules}});
    let chain = body["firewall_rules"]["firewall_rule"]
        .as_array_mut()
        .ok_or(INVALID_CHAIN)?;
    for rule in chain {
        let fields = rule.as_object_mut().ok_or(INVALID_CHAIN)?;
        fields.retain(|key, value| key != "position" && value != "");
    }
    request(
        token,
        uuid,
        "/firewall_rule",
        Some(body),
        StatusCode::NO_CONTENT,
    )
    .await?;
    Ok(())
}

/// Sets only the public firewall switch and defaults. Each false drop flag means accept.
/// Success means UpCloud accepted the change. Enforcement can lag the response.
///
/// # Errors
/// Returns an error on invalid input, request failure or a mismatched server response.
pub async fn set_firewall(
    token: &str,
    uuid: &str,
    enabled: bool,
    incoming_drop: bool,
    outgoing_drop: bool,
) -> Result<(), String> {
    let action = |drop| if drop { "drop" } else { "accept" };
    let body = json!({"server": {
        "firewall": if enabled { "on" } else { "off" },
        (INCOMING): action(incoming_drop),
        (OUTGOING): action(outgoing_drop),
    }});
    let response = request(token, uuid, "", Some(body), StatusCode::ACCEPTED).await?;
    read_server(response, uuid).await?;
    Ok(())
}

#[cfg(any(test, feature = "test-fixtures"))]
tokio::task_local! {
    static TEST_SERVER: std::net::SocketAddr;
}

/// Routes calls in this future to a loopback HTTP simulator.
/// Test builds reject unscoped calls, including those from separately spawned tasks.
///
/// # Panics
/// Panics if the simulator address is not loopback.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn with_test_server<F: Future>(addr: std::net::SocketAddr, future: F) -> F::Output {
    assert!(addr.ip().is_loopback(), "UpCloud simulator must be local");
    TEST_SERVER.scope(addr, future).await
}

const INCOMING: &str = "firewall_public_default_incoming_action";
const OUTGOING: &str = "firewall_public_default_outgoing_action";
const INVALID_RESPONSE: &str = "invalid UpCloud response";
const INVALID_CHAIN: &str = "invalid UpCloud firewall rule chain";
// Room for 1000 rules including escaped comments, with a bound on provider input.
const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;

static CLIENT: LazyLock<Result<Client, &'static str>> = LazyLock::new(|| {
    orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(15))
        .https_only(!cfg!(any(test, feature = "test-fixtures")))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| "could not initialize UpCloud client")
});

async fn request(
    token: &str,
    uuid: &str,
    suffix: &str,
    body: Option<Value>,
    expected: StatusCode,
) -> Result<Response, String> {
    // UpCloud's serverUuid is a lowercase, hyphenated RFC 4122 UUIDv4.
    let id = Uuid::try_parse(uuid).map_err(|_| "invalid UpCloud server UUID")?;
    if id.get_version() != Some(Version::Random)
        || id.get_variant() != Variant::RFC4122
        || id.to_string() != uuid
    {
        return Err("invalid UpCloud server UUID".into());
    }
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("invalid UpCloud bearer token".into());
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    let origin = TEST_SERVER
        .try_with(|addr| format!("http://{addr}"))
        .map_err(|_| "missing UpCloud simulator")?;
    #[cfg(not(any(test, feature = "test-fixtures")))]
    let origin = "https://api.upcloud.com";

    let client = CLIENT.as_ref().map_err(|err| *err)?;
    let url = format!("{origin}/1.3/server/{id}{suffix}");
    let request = match body {
        Some(body) => client.put(url).json(&body),
        None => client.get(url),
    };
    let response = request
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                "UpCloud request timed out"
            } else {
                "UpCloud request failed"
            }
        })?;
    if response.status() != expected {
        return Err(format!(
            "unexpected UpCloud HTTP status {}",
            response.status().as_u16()
        ));
    }
    Ok(response)
}

async fn read_json<T: serde::de::DeserializeOwned>(response: Response) -> Result<T, String> {
    orbit_http::read_bounded_json(response, RESPONSE_LIMIT)
        .await
        .map_err(|_| INVALID_RESPONSE.into())
}

async fn read_server(response: Response, uuid: &str) -> Result<Value, String> {
    #[derive(Deserialize)]
    struct Server {
        server: Value,
    }
    let Server { server } = read_json(response).await?;
    if server.get("uuid").and_then(Value::as_str) != Some(uuid) {
        return Err("UpCloud server identity mismatch".into());
    }
    for (key, allowed) in [
        ("firewall", ["on", "off"]),
        (INCOMING, ["accept", "drop"]),
        (OUTGOING, ["accept", "drop"]),
    ] {
        if let Some(value) = server.get(key)
            && !allowed.contains(&value.as_str().ok_or(INVALID_RESPONSE)?)
        {
            return Err(INVALID_RESPONSE.into());
        }
    }
    Ok(server)
}

#[derive(Deserialize)]
struct Chain {
    firewall_rules: Rules,
}

#[derive(Deserialize)]
struct Rules {
    firewall_rule: Vec<Value>,
}

// GET includes every field, using "" for unrestricted conditions. PUT omits
// those conditions and position. Never silently discard a rule or unknown match.
fn validate_rules(rules: &[Value], reading: bool) -> Result<(), String> {
    const FIELDS: [&str; 15] = [
        "action",
        "direction",
        "comment",
        "position",
        "family",
        "protocol",
        "icmp_type",
        "source_address_start",
        "source_address_end",
        "source_port_start",
        "source_port_end",
        "destination_address_start",
        "destination_address_end",
        "destination_port_start",
        "destination_port_end",
    ];
    if rules.len() > 1000 || (!reading && rules.is_empty()) {
        return Err(INVALID_CHAIN.into());
    }
    let snapshot = reading || rules.iter().any(|rule| rule.get("position").is_some());
    for (index, rule) in rules.iter().enumerate() {
        let fields = rule.as_object().ok_or(INVALID_CHAIN)?;
        if snapshot {
            let position = rule["position"].as_str().ok_or(INVALID_CHAIN)?;
            if fields.len() != FIELDS.len()
                || position.starts_with(['0', '+'])
                || position.parse::<usize>() != Ok(index + 1)
            {
                return Err(INVALID_CHAIN.into());
            }
        }
        if fields.iter().any(|(key, value)| {
            !FIELDS.contains(&key.as_str())
                || !value.is_string()
                || (!snapshot && key != "comment" && value == "")
        }) || !valid_rule(rule)
        {
            return Err(INVALID_CHAIN.into());
        }
    }
    Ok(())
}

fn valid_rule(rule: &Value) -> bool {
    let field = |key: &str| rule[key].as_str().unwrap_or_default();
    let family = field("family");
    let protocol = field("protocol");
    let icmp = field("icmp_type");
    let addresses = |start: &str, end: &str| match family {
        "IPv4" => valid_range::<Ipv4Addr>(start, end),
        "IPv6" => valid_range::<Ipv6Addr>(start, end),
        _ => start.is_empty() && end.is_empty(),
    };
    let ports = |start: &str, end: &str| {
        (start.is_empty() && end.is_empty())
            || (matches!(protocol, "tcp" | "udp") && valid_range::<NonZeroU16>(start, end))
    };
    matches!(field("action"), "accept" | "drop")
        && matches!(field("direction"), "in" | "out")
        && field("comment").chars().count() <= 250
        && matches!(family, "" | "IPv4" | "IPv6")
        && (protocol.is_empty()
            || (!family.is_empty() && matches!(protocol, "tcp" | "udp" | "icmp")))
        && (icmp.is_empty() || (protocol == "icmp" && icmp.parse::<u8>().is_ok()))
        && addresses(field("source_address_start"), field("source_address_end"))
        && addresses(
            field("destination_address_start"),
            field("destination_address_end"),
        )
        && ports(field("source_port_start"), field("source_port_end"))
        && ports(
            field("destination_port_start"),
            field("destination_port_end"),
        )
}

fn valid_range<T: FromStr + Ord>(start: &str, end: &str) -> bool {
    (start.is_empty() && end.is_empty())
        || matches!((start.parse::<T>(), end.parse::<T>()), (Ok(a), Ok(b)) if a <= b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::HeaderMap, response::Redirect, routing::get};
    use tokio::net::TcpListener;

    const UUID: &str = "0414e0d7-4436-4037-9dd8-6eaf47dce599";
    const TOKEN: &str = "synthetic-token";

    async fn simulate(app: Router, test: impl Future<Output = ()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::select! {
            result = axum::serve(listener, app).into_future() => panic!("simulator stopped: {result:?}"),
            () = with_test_server(addr, test) => {}
        }
    }

    fn rule() -> Value {
        json!({
            "position": "1", "direction": "in", "action": "accept", "comment": "office",
            "protocol": "tcp", "family": "IPv4", "icmp_type": "",
            "source_address_start": "192.0.2.1", "source_address_end": "192.0.2.255",
            "destination_port_start": "22", "destination_port_end": "22",
            "destination_address_start": "", "destination_address_end": "",
            "source_port_start": "", "source_port_end": ""
        })
    }

    #[tokio::test]
    async fn reads_server_and_replaces_ordered_public_chain() {
        let path = format!("/1.3/server/{UUID}");
        let server = || Json(json!({"server": {"uuid": UUID, "firewall": "on"}}));
        let app = Router::new()
            .route(
                &path,
                get(move |headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer synthetic-token");
                    assert_eq!(headers["accept"], "application/json");
                    server()
                })
                .put(move |Json(body): Json<Value>| async move {
                    assert_eq!(
                        body,
                        json!({"server": {
                            "firewall": "on", "firewall_public_default_incoming_action": "drop",
                            "firewall_public_default_outgoing_action": "accept"
                        }})
                    );
                    (StatusCode::ACCEPTED, server())
                }),
            )
            .route(
                &format!("{path}/firewall_rule"),
                get(|| async {
                    let mut last = rule();
                    last["position"] = json!("2");
                    last["action"] = json!("drop");
                    last["direction"] = json!("out");
                    Json(json!({"firewall_rules":{"firewall_rule":[rule(),last]}}))
                })
                .put(|Json(body): Json<Value>| async move {
                    let mut first = json!({
                        "direction": "in", "action": "accept", "comment": "office",
                        "protocol": "tcp", "family": "IPv4",
                        "source_address_start": "192.0.2.1", "source_address_end": "192.0.2.255",
                        "destination_port_start": "22", "destination_port_end": "22"
                    });
                    let expected_first = first.clone();
                    first["action"] = json!("drop");
                    first["direction"] = json!("out");
                    assert_eq!(
                        body,
                        json!({"firewall_rules":{"firewall_rule":[expected_first, first]}})
                    );
                    StatusCode::NO_CONTENT
                }),
            );
        simulate(app, async {
            assert_eq!(
                get_server(TOKEN, UUID).await.unwrap(),
                json!({"uuid": UUID, "firewall": "on"})
            );
            let rules = get_rules(TOKEN, UUID).await.unwrap();
            assert_eq!(rules[0], rule());
            replace_rules(TOKEN, UUID, &rules).await.unwrap();
            set_firewall(TOKEN, UUID, true, true, false).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn refuses_redirects_mismatched_identity_and_partial_responses_without_echoing_input() {
        let path = format!("/1.3/server/{UUID}");
        let app = Router::new()
            .route(
                &path,
                get(|| async { Redirect::temporary("/synthetic-token") }).put(|| async {
                    (
                        StatusCode::ACCEPTED,
                        Json(json!({"server":{"uuid": TOKEN}})),
                    )
                }),
            )
            .route(
                &format!("{path}/firewall_rule"),
                get(|| async {
                    Json(json!({"firewall_rules":{"firewall_rule":[rule(),{"comment":TOKEN}]}}))
                })
                .put(|| async { (StatusCode::FORBIDDEN, TOKEN) }),
            );
        simulate(app, async {
            let rule = json!({"direction":"in","action":"drop"});
            let errors = [
                get_server(TOKEN, UUID).await.unwrap_err(),
                set_firewall(TOKEN, UUID, false, false, true)
                    .await
                    .unwrap_err(),
                get_rules(TOKEN, UUID).await.unwrap_err(),
                replace_rules(TOKEN, UUID, &[rule]).await.unwrap_err(),
            ];
            assert!(errors[0].contains("307"));
            assert!(errors[3].contains("403"));
            assert!(errors.iter().all(|err| !err.contains(TOKEN)));
        })
        .await;
    }

    #[tokio::test]
    async fn rejects_invalid_paths_and_unsafe_replacements_before_sending() {
        simulate(
            Router::new().fallback(
                get(|| async { Json(json!({"firewall_rules":{"firewall_rule":[]}})) })
                    .put(|| async { StatusCode::NO_CONTENT }),
            ),
            async {
                assert!(get_rules(TOKEN, UUID).await.unwrap().is_empty());
                let valid = json!({"action":"drop", "direction":"in"});
                for input in [
                    vec![],
                    vec![valid.clone(), Value::Null],
                    vec![rule(), rule()],
                    vec![json!({"action":"accept", "direction":"in", "family":"IPv4",
                        "source_address_start":"192.0.2.1"})],
                    vec![valid.clone(); 1001],
                ] {
                    assert_eq!(
                        replace_rules(TOKEN, UUID, &input).await.unwrap_err(),
                        "invalid UpCloud firewall rule chain"
                    );
                }
                assert!(
                    replace_rules(TOKEN, &format!("{UUID}/../other"), &[valid])
                        .await
                        .is_err()
                );
            },
        )
        .await;
    }
}
