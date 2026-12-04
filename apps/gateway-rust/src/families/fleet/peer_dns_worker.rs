use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::{
    activity_http::{Answer, error},
    engine,
};

const KIND: &str = "fleet.peer_dns";
const CONFIGURATION: &str = "/etc/wireguard/orbit.conf";
type Plan = Vec<(&'static str, Value)>;

pub(super) async fn qualify(
    operation: i64,
    node: i64,
    intent: &Value,
) -> Result<Option<Plan>, Answer> {
    if !std::env::var("ORBIT_RUST_RECEIPT_PLANS")
        .is_ok_and(|plans| plans.split(',').any(|kind| kind == KIND))
        || !engine::supports_local_plan(crate::families::instance_fleet::peer_dns::PLAN).await
    {
        return Ok(None);
    }
    let Ok(Ok(report)) =
        tokio::time::timeout(Duration::from_secs(2), engine::node_report(node)).await
    else {
        return Ok(None);
    };
    let actions = [
        "wireguard.link.read",
        "file.read",
        "wireguard.dns_hook.ensure",
        "file.ensure",
        "resolved.link.ensure",
        "resolved.query.read",
    ];
    let supports = |field: &str, values: &[&str]| {
        report[field].as_array().is_some_and(|supported| {
            values
                .iter()
                .all(|value| supported.iter().any(|entry| entry == *value))
        })
    };
    if !supports("actions", &actions)
        || !supports("node_targets", &actions)
        || !supports("features", &["wireguard.dns_hook.insert"])
    {
        return Ok(None);
    }
    let read = |step, action, input| engine::request_read(operation, node, step, action, input);
    let observations = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(
            read(
                "peer-dns-link",
                "wireguard.link.read",
                json!({"interface":"orbit"})
            ),
            read(
                "peer-dns-config",
                "file.read",
                json!({"path":CONFIGURATION})
            ),
            read(
                "peer-dns-uplink",
                "resolved.query.read",
                json!({"name":"example.com","link":"orbit"})
            ),
        )
    })
    .await;
    let unsupported = || {
        error(
            StatusCode::CONFLICT,
            "vpn.peer_dns_state_unsupported",
            "The live WireGuard peer and its configuration could not be verified.",
            json!({}),
        )
    };
    let Ok((Ok(Some(link)), Ok(Some(configuration)), Ok(Some(uplink)))) = observations else {
        return Err(unsupported());
    };
    let decode = |row: Value| {
        row["stdout"]
            .as_str()
            .and_then(|stdout| serde_json::from_str::<Value>(stdout).ok())
            .unwrap_or_default()
    };
    let [link, configuration, uplink] = [link, configuration, uplink].map(decode);
    let key = &intent["public_key"];
    let digest = configuration["sha256"]
        .as_str()
        .filter(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        .ok_or_else(unsupported)?;
    if link["up"] != true
        || link["public_key"] != *key
        || configuration["type"] != "file"
        || configuration["uid"] != 0
    {
        return Err(unsupported());
    }
    if uplink["on_link"] != false {
        return Err(error(
            StatusCode::CONFLICT,
            "vpn.peer_dns_uplink_missing",
            "The peer could not resolve a public name on its uplink.",
            json!({}),
        ));
    }
    let Some(server) = intent["server"].as_str() else {
        return Err(unsupported());
    };
    let domains = intent["domains"]
        .as_array()
        .ok_or_else(unsupported)?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(unsupported)?;
    let marker = format!("orbit\n{server}\n{}\n", domains.join("\n"));
    let steps = vec![
        (
            "dns-hook",
            json!({"action":"wireguard.dns_hook.ensure","node":node,"input":{
                "interface":"orbit","configuration":CONFIGURATION,"lock":"/run/lock/orbit-wireguard-peer.lock",
                "recovery_markers":["/etc/wireguard/.orbit.peer-transaction","/etc/wireguard/.orbit.native-network-transaction"],
                "public_key":key,"from_sha256":digest,"server":server,"domains":domains,
            }}),
        ),
        (
            "dns-marker",
            json!({"action":"file.ensure","node":node,"input":{
                "path":"/etc/wireguard/orbit.dns-link","state":"file","content":{"blob":{"base64":STANDARD.encode(marker)}},
                "owner":{"user":"root","group":"root","mode":"0600"},
            }}),
        ),
        (
            "dns-policy",
            json!({"action":"resolved.link.ensure","node":node,"input":{
                "link":"orbit","servers":[server],"domains":domains.iter().map(|domain|format!("~{domain}")).collect::<Vec<_>>(),
                "default_route":false,
            }}),
        ),
        (
            "private-resolution",
            json!({"action":"resolved.query.read","node":node,"input":{"name":intent["probe"],"link":"orbit"},"expect":{"on_link":true}}),
        ),
        (
            "public-resolution",
            json!({"action":"resolved.query.read","node":node,"input":{"name":"example.com","link":"orbit"},"expect":{"on_link":false}}),
        ),
    ];
    for (name, spec) in [&steps[0], &steps[2]] {
        if engine::sign_order_with(
            i64::MAX,
            name,
            node,
            spec["action"].as_str().unwrap_or_default(),
            &node.to_string(),
            spec["input"].clone(),
            |payload| {
                payload.expires_ms = i64::MAX as u64;
                Ok(())
            },
        )
        .is_err()
        {
            return Ok(None);
        }
    }
    Ok(Some(steps))
}

pub(super) async fn bind(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node: i64,
    lock: &str,
    at: &str,
    steps: &Plan,
) -> laravel::Result<()> {
    let mut plan = serde_json::Map::new();
    let mut after = json!([]);
    for (name, spec) in steps {
        tx.query("insert into operation_engine_steps (operation_id,name,node_id,action,target,after,status,sends,
            budget_ms,resend_ms,optional,success,created_at,updated_at)
            values (?,?,?,?,?,?,'pending',0,180000,10000,0,?,?,?)")
            .bind(id).bind(*name).bind(node).bind(spec["action"].as_str()).bind(node.to_string()).bind(after.to_string())
            .bind(if spec["expect"].is_null() { "applied" } else { "output" })
            .bind(at).bind(at).statement().await?;
        after = json!([name]);
        plan.insert((*name).into(), spec.clone());
    }
    let longest = tx
        .query(
            "select max(unixepoch(finished_at) - unixepoch(started_at)) from operations
        where kind = ? and status = 'succeeded' and started_at is not null
        and finished_at >= datetime('now', '-14 days') and finished_at <= datetime('now')
        and finished_at >= started_at and json_extract(state, '$.swamp_run_id') is not null",
        )
        .bind(KIND)
        .scalar::<Option<i64>>()
        .await?
        .flatten();
    let budget = longest.map_or(1800, |seconds| ((seconds + 39) / 40 * 60).max(900));
    let admitted = engine::now_ms();
    let state = json!({"swamp_run_id":format!("engine-{id}"),"engine":{
        "owner":"rust","start_pending":true,"admitted_ms":admitted,"budget_seconds":budget,
        "deadline_ms":admitted+budget*1000,
        "receipt_plan":{"kind":KIND,"fence":lock,"steps":plan}
    }});
    tx.query("update operations set sequence = sequence + 1, state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    crate::firewall_notices::operation(tx, id, false, false).await?;
    Ok(())
}
