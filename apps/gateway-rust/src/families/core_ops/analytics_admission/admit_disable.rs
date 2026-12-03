use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    admit_enable::{
        active_analytics, busy, dns_publishers, host, router, setting, snapshot_dns, unavailable,
    },
    publication,
    tracking::{self, Identity},
    workflow,
};
use crate::{
    activity_http::{Answer, gateway_db},
    credential_admission::Replay,
    engine, firewall_notices, public_http,
    route_engine::invalid,
    route_publication::{catalog::Config, contributions::Contributions, dns},
};

const KIND: &str = "analytics.disable";
const WORKFLOW: &str = "operation-analytics-disable-direct";

fn affected(old: &[Identity]) -> laravel::Result<BTreeSet<i64>> {
    let mut nodes = BTreeSet::new();
    for route in old {
        nodes.insert(router(route)?);
        if route.publication == "public" {
            nodes.extend(route.ingress_node_id);
        }
        if let Some(prior) = route.transition_node_id.or(route.transition_router_id) {
            nodes.insert(prior);
            if route.publication == "public" {
                nodes.extend(route.transition_ingress_id);
            }
        }
    }
    Ok(nodes)
}

pub(crate) async fn requirements(instance: i64) -> laravel::Result<(BTreeSet<i64>, bool)> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    let old = tracking::snapshot(&mut tx, instance).await?;
    if old.is_empty() {
        return Ok((BTreeSet::new(), false));
    }
    let nodes = affected(&old)?;
    let needs_dns = !nodes.is_empty() && !dns_publishers(&mut tx).await?.is_empty();
    Ok((nodes, needs_dns))
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub deadline: crate::families::core_ops::publication_http::Deadline,
    pub instance: i64,
    pub instance_node: i64,
    pub caddy: Vec<(i64, Contributions)>,
    pub dns: Option<Vec<dns::Hostname>>,
}

pub(crate) async fn commit(
    request_id: &str,
    caller: i64,
    replay: Option<Replay>,
    request: Request,
) -> laravel::Result<Answer> {
    let Request {
        deadline,
        instance,
        instance_node,
        caddy,
        dns: dns_contributions,
    } = request;
    let contribution_count = caddy.len();
    let contributions: BTreeMap<_, _> = caddy.into_iter().collect();
    if contributions.len() != contribution_count {
        return Ok(unavailable());
    }
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    let pre_old = tracking::snapshot(&mut tx, instance).await?;
    let nodes = affected(&pre_old)?;
    let publishes_dns = !nodes.is_empty() && !dns_publishers(&mut tx).await?.is_empty();
    if !nodes.iter().eq(contributions.keys()) || publishes_dns != dns_contributions.is_some() {
        return Ok(busy());
    }
    tx.rollback().await?;

    let (home, checkout, web, manifest) = if pre_old.is_empty() {
        (PathBuf::new(), String::new(), String::new(), Value::Null)
    } else {
        let home = PathBuf::from(crate::var("ORBIT_HOME", "/var/lib/orbit"));
        let checkout = crate::var("ORBIT_GATEWAY_CHECKOUT", "/srv/orbit/apps/gateway");
        let web = crate::var("ORBIT_GATEWAY_WEB", "/srv/orbit/apps/web");
        let manifests = tokio::fs::read(crate::var(
            "ORBIT_AGENT_DELIVERY",
            "/var/lib/orbit/agent.json",
        ))
        .await?;
        let manifest: Value = serde_json::from_slice(&manifests)?;
        (home, checkout, web, manifest)
    };

    let _writer = engine::WRITER.lock().await;
    let mut tx = db.begin().await?;
    tx.query("update operations set sequence=sequence where 0")
        .statement()
        .await?;
    if let Some(identity) = &replay
        && let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, KIND, identity, request_id).await?
    {
        return Ok(answer);
    }
    let bound = tx
        .query("select node_id from instances where id=?")
        .bind(instance)
        .scalar::<i64>()
        .await?;
    if bound != Some(instance_node) || caller <= 0 {
        return Ok(busy());
    }
    let old = tracking::snapshot(&mut tx, instance).await?;
    let publishers = dns_publishers(&mut tx).await?;
    let current_nodes = affected(&old)?;
    let current_publishes_dns = !current_nodes.is_empty() && !publishers.is_empty();
    if current_nodes != nodes
        || current_publishes_dns != publishes_dns
        || old.is_empty() != pre_old.is_empty()
    {
        return Ok(busy());
    }

    let lock = format!("instance_analytics:{instance}");
    let locked = tx
        .query("select id from operations where lock_key=? and status in ('queued','running','waiting')")
        .bind(&lock)
        .scalar::<i64>()
        .await?;
    if locked.is_some() {
        return Ok(busy());
    }

    let analytics = active_analytics(&mut tx).await?;
    let owner = tracking::owner(&mut tx, instance).await?;
    let node_id = analytics.as_ref().map_or(instance_node, |row| row.node_id);
    let assignment_id = analytics.as_ref().map(|row| row.assignment_id);
    let base_url = analytics.as_ref().map(|_| "https://analytics.orbit");
    let binding_key = format!("analytics.site.{instance}");
    let previous_binding = setting(&mut tx, &binding_key).await?;
    let previous: Value = previous_binding
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or(Value::Null);
    let at = engine::now();

    if old.is_empty() {
        let native = match (workflow::Publication {
            caddy: Vec::new(),
            cleanup: Vec::new(),
            leaves: Vec::new(),
            dns: Vec::new(),
            root_certificate: String::new(),
        })
        .native_input(&mut tx, workflow::Action::Disable, previous.clone())
        .await?
        {
            Ok(native) => native,
            Err(answer) => return Ok(answer),
        };
        let stored = json!({
            "instance_id": instance,
            "instance_node_id": instance_node,
            "enabled": false,
            "assignment_id": assignment_id,
            "base_url": base_url,
            "site": previous,
            "previous_binding": previous_binding,
            "owner": owner,
            "hosts": [],
            "tracking_snapshot": [],
            "dns_node_ids": publishers,
            "tracking": {
                "publish": [],
                "remove": [],
                "snapshot": [],
                "certificates": [],
                "cleanup": [],
                "caddy_node_ids": [],
                "dns_node_ids": [],
                "router_node_ids": [],
                "ingress_node_ids": [],
                "public_verify_node_ids": [],
                "firewall_node_ids": [],
                "cleanup_caddy_node_ids": [],
                "public_verifications": [],
            },
            "certificates": [],
            "participant_node_ids": [node_id],
            "native_disable": native,
        });
        let result = json!({
            "ready": true,
            "enabled": false,
            "detached": true,
            "domain": previous.get("domain").cloned().unwrap_or(Value::Null),
            "timezone": previous.get("timezone").cloned().unwrap_or(Value::Null),
        });
        let id = tx.query("insert into operations
            (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,triggered_by,
                request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at,write_nodes)
            values (1,?,'instance',?,?,?,'[]','queued',1,0,'operator',?,?,?,null,?,?,'[]') returning id")
            .bind(KIND)
            .bind(instance)
            .bind(node_id)
            .bind(stored.to_string())
            .bind(request_id)
            .bind(replay.as_ref().map(|value| &value.key))
            .bind(replay.as_ref().map(|value| &value.fingerprint))
            .bind(&at)
            .bind(&at)
            .insert_returning_id()
            .await?
            .ok_or_else(|| invalid("analytics.operation_missing"))?;
        firewall_notices::operation(&mut tx, id, true, true).await?;
        tx.query("delete from settings where scope_type='gateway' and scope_id=0 and key=?")
            .bind(&binding_key)
            .statement()
            .await?;
        tx.query(
            "update operations set status='succeeded',sequence=2,result=?,started_at=?,finished_at=?,updated_at=? where id=?",
        )
        .bind(result.to_string())
        .bind(&at)
        .bind(&at)
        .bind(&at)
        .bind(id)
        .statement()
        .await?;
        firewall_notices::operation(&mut tx, id, false, true).await?;
        let answer = public_http::operation_receipt(&mut tx, id, request_id).await?;
        deadline.commit(tx).await?;
        return Ok(answer);
    }

    let config = Config {
        gateway_checkout: &checkout,
        gateway_web: &web,
        gateway_home: &home,
        gateway_release_node: None,
        websocket_port: 8790,
        activation: None,
    };
    let before_caddy = publication::capture(&mut tx, config, &contributions).await?;
    let before_dns = if publishes_dns {
        snapshot_dns(&mut tx, dns_contributions.as_deref().unwrap_or_default()).await?
    } else {
        Value::Null
    };
    let changes = tracking::reserve(&mut tx, instance, owner.as_ref(), &old, &[]).await?;
    let snapshot = tracking::snapshot(&mut tx, instance).await?;
    let after_caddy = publication::capture(&mut tx, config, &contributions).await?;
    let after_dns = match dns_contributions.as_deref() {
        Some(entries) => snapshot_dns(&mut tx, entries).await?,
        None => Value::Null,
    };
    if publishes_dns && std::env::var_os("SPIKE_TRACE_FAMILY_INGRESS").is_some() {
        let hashes = |files: &Value| {
            json!([
                files["records"]
                    .as_str()
                    .map(|records| hex::encode(Sha256::digest(records))),
                files["digest"],
            ])
        };
        eprintln!(
            "analytics-dns-parity {}",
            json!([hashes(&before_dns), hashes(&after_dns)])
        );
    }

    let mut cleanup = Vec::new();
    let mut recorded_cleanup = Vec::new();
    let mut seen_cleanup = BTreeSet::new();
    let mut old_ingress = BTreeSet::new();
    let mut cleanup_nodes = BTreeSet::new();
    for route in &old {
        let old_router = router(route)?;
        cleanup_nodes.insert(old_router);
        if route.publication == "public" {
            old_ingress.extend(route.ingress_node_id);
            cleanup_nodes.extend(route.ingress_node_id);
        }
        if let Some(prior_router) = route.transition_node_id.or(route.transition_router_id) {
            cleanup_nodes.insert(prior_router);
            if route.publication == "public" {
                old_ingress.extend(route.transition_ingress_id);
                cleanup_nodes.extend(route.transition_ingress_id);
            }
        }
        let prior_nodes: BTreeSet<_> = std::iter::once(old_router)
            .chain(route.transition_node_id.or(route.transition_router_id))
            .collect();
        let scope = format!("route-{}-router", route.id);
        for node in prior_nodes {
            if !seen_cleanup.insert((node, scope.clone())) {
                continue;
            }
            let prior = host(&mut tx, node).await?;
            let artifact = format!("{}-{}", prior.platform, prior.architecture);
            let pin = manifest["artifacts"][artifact]["sha256"]
                .as_str()
                .ok_or_else(|| invalid("certificate.scope_invalid"))?;
            cleanup.push(json!({"node_id": node, "leaf": {"user": prior.user, "scope": scope}}));
            recorded_cleanup.push(json!({
                "node_id": node,
                "user": prior.user,
                "scope": scope,
                "agent_sha256": pin,
                "route_id": route.id,
                "domain": route.domain,
                "in_use": false,
            }));
        }
    }

    let caddy = publication::changed_files(&before_caddy, &after_caddy)?;
    let dns_changes = if publishes_dns {
        publishers
            .iter()
            .map(|&node| {
                let mut before = before_dns.clone();
                let mut after = after_dns.clone();
                before["node_id"] = json!(node);
                after["node_id"] = json!(node);
                workflow::DnsChange {
                    node,
                    before,
                    after,
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    let native = match (workflow::Publication {
        caddy,
        cleanup,
        leaves: Vec::new(),
        dns: dns_changes,
        root_certificate: String::new(),
    })
    .native_input(&mut tx, workflow::Action::Disable, previous.clone())
    .await?
    {
        Ok(native) => native,
        Err(answer) => return Ok(answer),
    };
    let mut participants = vec![node_id];
    participants.extend(nodes.iter().copied().filter(|&node| node != node_id));
    if publishes_dns {
        participants.extend(
            publishers
                .iter()
                .copied()
                .filter(|node| *node != node_id && !nodes.contains(node)),
        );
    }
    let tracking_dns_nodes = if publishes_dns {
        publishers.clone()
    } else {
        Vec::new()
    };
    let stored = json!({
        "instance_id": instance,
        "instance_node_id": instance_node,
        "enabled": false,
        "assignment_id": assignment_id,
        "base_url": base_url,
        "site": previous,
        "previous_binding": previous_binding,
        "owner": owner,
        "hosts": [],
        "tracking_snapshot": old,
        "dns_node_ids": publishers,
        "tracking": {
            "publish": changes.publish,
            "remove": changes.remove,
            "snapshot": snapshot,
            "certificates": [],
            "cleanup": recorded_cleanup,
            "caddy_node_ids": nodes,
            "dns_node_ids": tracking_dns_nodes,
            "router_node_ids": [],
            "ingress_node_ids": [],
            "public_verify_node_ids": [],
            "firewall_node_ids": old_ingress,
            "cleanup_caddy_node_ids": cleanup_nodes,
            "public_verifications": [],
        },
        "certificates": [],
        "participant_node_ids": participants,
        "native_disable": native,
    });
    let write_nodes = json!(
        nodes
            .iter()
            .chain(tracking_dns_nodes.iter())
            .copied()
            .collect::<BTreeSet<_>>()
    );
    let id = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,triggered_by,
            request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at,write_nodes)
        values (1,?,'instance',?,?,?,'[]','queued',1,0,'operator',?,?,?,null,?,?,?) returning id")
        .bind(KIND)
        .bind(instance)
        .bind(node_id)
        .bind(stored.to_string())
        .bind(request_id)
        .bind(replay.as_ref().map(|value| &value.key))
        .bind(replay.as_ref().map(|value| &value.fingerprint))
        .bind(&at)
        .bind(&at)
        .bind(write_nodes.to_string())
        .insert_returning_id()
        .await?
        .ok_or_else(|| invalid("analytics.operation_missing"))?;
    public_http::stage_ordered_native_start(&mut tx, id, WORKFLOW).await?;
    firewall_notices::operation(&mut tx, id, true, true).await?;
    let answer = public_http::operation_receipt(&mut tx, id, request_id).await?;
    deadline.commit(tx).await?;
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::axum::http::StatusCode;

    async fn setup_db() -> laravel::Result<tempfile::NamedTempFile> {
        let file = tempfile::NamedTempFile::new()?;
        Ok(file)
    }

    #[tokio::test]
    async fn record_only_disable_detaches_site_replays_and_respects_fence() -> laravel::Result<()> {
        let file = setup_db().await?;
        let url = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table nodes (id integer primary key, name text, status text, wireguard_ip text)",
                "create table node_roles (id integer primary key, node_id integer, cluster_id integer, role text, status text, failed_step text)",
                "create table instances (id integer primary key, node_id integer)",
                "create table routes (id integer primary key, domain text unique, kind text, publication text, node_id integer, cluster_id integer,
                    transition_node_id integer, transition_cluster_id integer, transition_dns_moved_at text, status text, web_root text,
                    sites_published integer, provenance text, replacement_step text, created_at text, updated_at text)",
                "create table route_targets (route_id integer, instance_id integer)",
                "create table route_analytics_trackings (route_id integer primary key, instance_id integer, created_at text, updated_at text)",
                "create table settings (id integer primary key, scope_type text, scope_id integer, key text, value text, is_secret integer)",
                "create table operations (id integer primary key, operation_version integer, kind text, target_type text, target_id integer,
                    node_id integer, input text, state text, result text, status text, sequence integer, attempts integer,
                    current_step text, failed_step text, error_code text, triggered_by text, request_id text,
                    idempotency_key text, idempotency_fingerprint text, lock_key text, cancel_requested_at text,
                    started_at text, finished_at text, created_at text, updated_at text, write_nodes text)",
                "create table operation_idempotency_aliases (kind text, key text, operation_id integer, fingerprint text)",
                "insert into nodes values (1,'gateway','active','10.44.0.1')",
                "insert into node_roles values (1,1,null,'analytics','active',null)",
                "insert into instances values (42,1)",
                r#"insert into settings (scope_type,scope_id,key,value,is_secret) values
                    ('gateway',0,'analytics.site.42','{"domain":"shop.fixture.test","timezone":"Europe/Amsterdam"}',0)"#,
            ] {
                db.query(sql).statement().await?;
            }

            let req = || Request {
                deadline: crate::families::core_ops::publication_http::Deadline::from_headers(&Default::default()),
                instance: 42,
                instance_node: 1,
                caddy: Vec::new(),
                dns: None,
            };
            let replay = || {
                Some(Replay {
                    key: "disable-key".into(),
                    fingerprint: "a".repeat(64),
                })
            };

            let mut late = req();
            let headers = laravel::axum::http::HeaderMap::from_iter([
                (laravel::axum::http::HeaderName::from_static("x-orbit-admission-deadline-ms"), "1".parse().unwrap()),
            ]);
            late.deadline = crate::families::core_ops::publication_http::Deadline::from_headers(&headers);
            assert!(commit("late", 1, None, late).await.is_err());
            assert_eq!(db.query("select count(*) from operations").scalar::<i64>().await?, Some(0));
            assert_eq!(db.query("select count(*) from settings where key='analytics.site.42'").scalar::<i64>().await?, Some(1));

            let (status, body, _) = commit("req-1", 1, replay(), req()).await?;
            assert_eq!(status, StatusCode::ACCEPTED);
            assert_eq!(body["data"]["status"], "succeeded");
            assert_eq!(
                body["data"]["result"],
                json!({"ready":true,"enabled":false,"detached":true,"domain":"shop.fixture.test","timezone":"Europe/Amsterdam"})
            );
            let remaining: i64 = db
                .query("select count(*) from settings where key='analytics.site.42'")
                .scalar()
                .await?
                .unwrap();
            assert_eq!(remaining, 0);

            let (replay_status, replay_body, _) = commit("req-2", 1, replay(), req()).await?;
            assert_eq!(replay_status, StatusCode::ACCEPTED);
            assert_eq!(replay_body["data"]["id"], body["data"]["id"]);

            db.query("insert into operations (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,lock_key)
                values (1,'analytics.enable','instance',42,1,'{}','{}','running',1,0,'instance_analytics:42')")
                .statement()
                .await?;
            let (busy_status, busy_body, _) = commit("req-3", 1, None, req()).await?;
            assert_eq!(busy_status, StatusCode::CONFLICT);
            assert_eq!(busy_body["error"]["code"], "operation.target_busy");
            Ok(())
        })
        .await
    }
}
