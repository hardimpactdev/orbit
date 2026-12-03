use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    input::EnableInput,
    publication,
    tracking::{self, Identity},
    workflow,
};
use crate::{
    activity_http::{Answer, error, gateway_db},
    credential_admission::Replay,
    engine, firewall_notices, public_http,
    route_engine::{invalid, valid_domain},
    route_publication::{
        self,
        catalog::Config,
        certificates::{self, CertificateNode, PublicRoot},
        contributions::Contributions,
        dns,
    },
    swamp_execution_copies::{self, Copy},
};

const KIND: &str = "analytics.enable";
const WORKFLOW: &str = "operation-analytics-enable-direct";

#[derive(laravel::db::FromRow)]
pub(super) struct Analytics {
    pub(super) node_id: i64,
    pub(super) assignment_id: i64,
    pub(super) wireguard_ip: String,
}

#[derive(laravel::db::FromRow)]
pub(super) struct Host {
    pub(super) user: String,
    pub(super) platform: String,
    pub(super) architecture: String,
    pub(super) wireguard_ip: Option<String>,
    pub(super) lan_ip: Option<String>,
}

pub(super) fn reject(status: StatusCode, code: &'static str, message: &'static str) -> Answer {
    error(status, code, message, json!({}))
}

pub(super) fn busy() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "operation.target_busy",
        "Another Operation owns this target.",
    )
}

pub(super) fn unavailable() -> Answer {
    reject(
        StatusCode::SERVICE_UNAVAILABLE,
        "analytics.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
    )
}

pub(super) fn router(route: &Identity) -> laravel::Result<i64> {
    route
        .node_id
        .or(route.router_node_id)
        .ok_or_else(|| invalid("analytics.tracking_changed"))
}

fn affected(owner: &Identity, old: &[Identity]) -> laravel::Result<BTreeSet<i64>> {
    let mut nodes = BTreeSet::new();
    for route in std::iter::once(owner).chain(old) {
        nodes.insert(router(route)?);
        if route.publication == "public" {
            nodes.extend(route.ingress_node_id);
        }
        nodes.extend(route.transition_node_id.or(route.transition_router_id));
        nodes.extend(route.transition_ingress_id);
    }
    Ok(nodes)
}

pub(super) async fn host(tx: &mut AnyTransaction<'_>, node: i64) -> laravel::Result<Host> {
    tx.query("select user,platform,architecture,wireguard_ip,lan_ip from nodes where id=?")
        .bind(node)
        .select_one_as()
        .await?
        .ok_or_else(|| invalid("analytics.tracking_changed"))
}

#[derive(laravel::db::FromRow)]
struct Setting {
    value: String,
    is_secret: bool,
}

pub(super) async fn setting(
    tx: &mut AnyTransaction<'_>,
    key: &str,
) -> laravel::Result<Option<String>> {
    let row = tx.query("select value,is_secret from settings where scope_type='gateway' and scope_id=0 and key=? and value is not null")
        .bind(key).select_one_as::<Setting>().await?;
    row.map(|row| {
        if row.is_secret {
            laravel::crypt::decrypt_string(&row.value)
        } else {
            Ok(row.value)
        }
    })
    .transpose()
}

async fn credentials(
    tx: &mut AnyTransaction<'_>,
    domain: &str,
    goals: bool,
) -> laravel::Result<Result<Value, Answer>> {
    let email = setting(tx, "analytics.management_email")
        .await?
        .filter(|s| !s.is_empty());
    let password = setting(tx, "analytics.management_password")
        .await?
        .filter(|s| !s.is_empty());
    let api_key = setting(tx, "analytics.stats_api_key")
        .await?
        .filter(|s| !s.is_empty());
    let (Some(email), Some(password), Some(api_key)) = (email, password, api_key) else {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "analytics.credentials_missing",
            "Protected Plausible management credentials are required.",
        )));
    };
    let token = setting(tx, &format!("analytics.plugins.{domain}")).await?;
    if goals
        && !token
            .as_ref()
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|byte| (0x21..=0x7e).contains(&byte)))
    {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "analytics.goals_credentials_missing",
            "The admitted site requires its Plausible plugins token.",
        )));
    }
    let mut value = json!({"email":email,"password":password,"apiKey":api_key});
    if let Some(token) = token {
        value["plugins"] = json!({"domain":domain,"token":token});
    }
    Ok(Ok(value))
}

pub(super) async fn dns_publishers(tx: &mut AnyTransaction<'_>) -> laravel::Result<Vec<i64>> {
    #[derive(laravel::db::FromRow)]
    struct Publisher {
        id: i64,
    }
    Ok(tx.query("select n.id from nodes n where n.status='active' and exists (
        select 1 from node_roles r where r.node_id=n.id and r.role='vpn' and r.status='active') order by n.id")
        .select_as::<Publisher>().await?.into_iter().map(|row| row.id).collect())
}

pub(super) async fn snapshot_dns(
    tx: &mut AnyTransaction<'_>,
    contributions: &[dns::Hostname],
) -> laravel::Result<Value> {
    #[derive(laravel::db::FromRow)]
    struct SiteNode {
        id: i64,
    }
    let nodes = tx
        .query("select id from nodes order by id")
        .select_as::<SiteNode>()
        .await?;
    let mut projected = Vec::new();
    for node in nodes {
        projected.extend(route_publication::catalog_routes::capture(tx, node.id).await?);
    }
    let sites: Vec<_> = projected
        .iter()
        .map(|site| dns::Site {
            domain: &site.domain,
            node: site.node_id,
            proxy: !site.upstreams.is_empty()
                || site.analytics_upstream.is_some()
                || site.local_unix_upstream.is_some()
                || site.local_http_upstream.is_some()
                || site.managed_tls_upstream.is_some(),
            secondary: site.secondary,
        })
        .collect();
    let files = dns::capture(tx, &sites, contributions).await?;
    Ok(
        json!({"records":files.records,"catalog":files.catalog,"digest":files.digest,"retired":files.retired}),
    )
}

pub(crate) async fn requirements(instance: i64) -> laravel::Result<(BTreeSet<i64>, bool)> {
    let db = gateway_db()?;
    let mut tx = db.begin().await?;
    if active_analytics(&mut tx).await?.is_none() {
        return Ok((BTreeSet::new(), false));
    }
    let Some(owner) = tracking::owner(&mut tx, instance).await? else {
        return Ok((BTreeSet::new(), false));
    };
    let old = tracking::snapshot(&mut tx, instance).await?;
    Ok((
        affected(&owner, &old)?,
        !dns_publishers(&mut tx).await?.is_empty(),
    ))
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub instance: i64,
    pub instance_node: i64,
    pub input: EnableInput,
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
        instance,
        instance_node,
        mut input,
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
    if active_analytics(&mut tx).await?.is_none() {
        return Ok(missing_role());
    }
    let Some(owner) = tracking::owner(&mut tx, instance).await? else {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "analytics.domain_required",
            "Analytics requires an authoritative Instance domain.",
        ));
    };
    let old = tracking::snapshot(&mut tx, instance).await?;
    let nodes = affected(&owner, &old)?;
    let publishes_dns = !dns_publishers(&mut tx).await?.is_empty();
    if !nodes.iter().eq(contributions.keys()) || publishes_dns != dns_contributions.is_some() {
        return Ok(busy());
    }
    tx.rollback().await?;
    let receipt_router = router(&owner)?;
    let receipt_requested = crate::var("ORBIT_RUST_RECEIPT_PLANS", "")
        .split(',')
        .any(|kind| kind == KIND);
    let signed_available = receipt_requested && supports_receipts(receipt_router).await?;
    let home = PathBuf::from(crate::var("ORBIT_HOME", "/var/lib/orbit"));
    let root = PublicRoot::load(&home).await?;
    let checkout = crate::var("ORBIT_GATEWAY_CHECKOUT", "/srv/orbit/apps/gateway");
    let web = crate::var("ORBIT_GATEWAY_WEB", "/srv/orbit/apps/web");
    let config = Config {
        gateway_checkout: &checkout,
        gateway_web: &web,
        gateway_home: &home,
        gateway_release_node: None,
        websocket_port: 8790,
        activation: None,
    };
    let manifests = tokio::fs::read(crate::var(
        "ORBIT_AGENT_DELIVERY",
        "/var/lib/orbit/agent.json",
    ))
    .await?;
    let manifest: Value = serde_json::from_slice(&manifests)?;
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
    let Some(analytics) = active_analytics(&mut tx).await? else {
        return Ok(missing_role());
    };
    let Some(owner) = tracking::owner(&mut tx, instance).await? else {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "analytics.domain_required",
            "Analytics requires an authoritative Instance domain.",
        ));
    };
    let old = tracking::snapshot(&mut tx, instance).await?;
    let publishers = dns_publishers(&mut tx).await?;
    if affected(&owner, &old)? != nodes || publishes_dns == publishers.is_empty() {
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
    for &node in &nodes {
        if route_publication::held(&mut tx, node).await? {
            return Ok(reject(
                StatusCode::CONFLICT,
                "route.publication_held",
                "A Route write holds a Node that serves the tracking host. Enable analytics again once it ends.",
            ));
        }
    }

    let default_host = format!("analytics.{}", owner.domain);
    if input.hosts.is_empty() {
        input.hosts.push(default_host.clone());
    }
    if input
        .hosts
        .iter()
        .any(|name| !valid_domain(name) || name.ends_with(".orbit"))
    {
        return Ok(reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            "analytics.host_invalid",
            "The tracking hostname is invalid.",
        ));
    }
    for name in &input.hosts {
        if !old.iter().any(|route| route.domain == *name)
            && tx
                .query("select id from routes where domain=?")
                .bind(name)
                .scalar::<i64>()
                .await?
                .is_some()
        {
            return Ok(reject(
                StatusCode::CONFLICT,
                "analytics.host_taken",
                "A tracking hostname belongs to another Route.",
            ));
        }
    }
    let credential_copy = match credentials(&mut tx, &owner.domain, !input.goals.is_empty()).await?
    {
        Ok(value) => value,
        Err(answer) => return Ok(answer),
    };
    let previous_binding = setting(&mut tx, &format!("analytics.site.{instance}")).await?;
    let previous: Value = previous_binding
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or(Value::Null);
    let site = json!({"domain":owner.domain,"previous_domain":previous["domain"],"timezone":input.timezone,"goals":input.goals});
    let before_caddy = publication::capture(&mut tx, config, &contributions).await?;
    let before_dns = if publishes_dns {
        snapshot_dns(&mut tx, dns_contributions.as_deref().unwrap_or_default()).await?
    } else {
        Value::Null
    };
    let changes = tracking::reserve(&mut tx, instance, Some(&owner), &old, &input.hosts).await?;
    let snapshot = tracking::snapshot(&mut tx, instance).await?;
    let publish: BTreeSet<_> = changes.publish.iter().copied().collect();
    let mut leaves = Vec::new();
    let mut certificate_input = Vec::new();
    let mut cleanup = Vec::new();
    let mut recorded_cleanup = Vec::new();
    let mut probes = Vec::new();
    let new_router = router(&owner)?;
    let target_router = host(&mut tx, new_router).await?;
    let mut ingress = BTreeSet::new();
    let mut old_ingress = BTreeSet::new();
    let mut routers = BTreeSet::new();
    let mut cleanup_nodes = BTreeSet::new();
    for row in &snapshot {
        if !publish.contains(&row.id) {
            continue;
        }
        routers.insert(new_router);
        let scope = format!("route-{}-router", row.id);
        let artifact = format!("{}-{}", target_router.platform, target_router.architecture);
        let pin = manifest["artifacts"][artifact]["sha256"]
            .as_str()
            .ok_or_else(|| invalid("certificate.scope_invalid"))?;
        let node = CertificateNode {
            id: new_router,
            user: &target_router.user,
            platform: &target_router.platform,
            agent_sha256: pin,
        };
        let mut leaf = certificates::route_leaf(&node, &scope, &row.domain, &root)?;
        leaf.version = hex::encode(Sha256::digest(format!(
            "{}:{}:{}",
            root.pem(),
            row.domain,
            scope
        )))[..16]
            .to_owned();
        let mut record = serde_json::to_value(&leaf)?;
        record["route_id"] = json!(row.id);
        leaves.push(leaf);
        certificate_input.push(record);
        if row.publication == "public" {
            let ingress_node = row
                .ingress_node_id
                .ok_or_else(|| invalid("analytics.tracking_changed"))?;
            ingress.insert(ingress_node);
            let ingress_host = host(&mut tx, ingress_node).await?;
            let artifact = format!("{}-{}", ingress_host.platform, ingress_host.architecture);
            let pin = manifest["artifacts"][artifact]["sha256"]
                .as_str()
                .ok_or_else(|| invalid("certificate.scope_invalid"))?;
            let address = target_router
                .lan_ip
                .as_ref()
                .or(target_router.wireguard_ip.as_ref())
                .ok_or_else(|| invalid("analytics.tracking_changed"))?;
            probes.push(
                json!({"node_id":ingress_node,"verification":{"protocol":"tls","agent_sha256":pin,
                "probe":{"address":address,"port":443,"domain":row.domain}}}),
            );
        }
    }
    for old in &old {
        let old_router = router(old)?;
        if old.publication == "public" {
            old_ingress.extend(old.ingress_node_id);
        }
        if !publish.contains(&old.id)
            || old_router != new_router
            || old.publication != owner.publication
        {
            cleanup_nodes.insert(old_router);
            cleanup_nodes.extend(old.ingress_node_id.filter(|_| old.publication == "public"));
        }
        let prior_nodes: BTreeSet<_> = std::iter::once(old_router)
            .chain(old.transition_node_id.or(old.transition_router_id))
            .collect();
        for node in prior_nodes {
            if publish.contains(&old.id) && node == new_router {
                continue;
            }
            let prior = host(&mut tx, node).await?;
            let scope = format!("route-{}-router", old.id);
            let artifact = format!("{}-{}", prior.platform, prior.architecture);
            let pin = manifest["artifacts"][artifact]["sha256"]
                .as_str()
                .ok_or_else(|| invalid("certificate.scope_invalid"))?;
            cleanup.push(json!({"node_id":node,"leaf":{"user":prior.user,"scope":scope}}));
            recorded_cleanup.push(
                json!({"node_id":node,"user":prior.user,"scope":scope,"agent_sha256":pin,
                "route_id":old.id,"domain":old.domain,"in_use":false}),
            );
        }
    }

    let (after_caddy, after_dns) =
        publication::prospective(&mut tx, &changes.publish, async |tx| {
            let caddy = publication::capture(tx, config, &contributions).await?;
            let dns = match dns_contributions.as_deref() {
                Some(entries) => snapshot_dns(tx, entries).await?,
                None => Value::Null,
            };
            Ok((caddy, dns))
        })
        .await?;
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
    let caddy = publication::changed_files(&before_caddy, &after_caddy)?;
    let dns_changes = publishers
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
        .collect();
    let native_probes = probes.iter().map(|probe| json!({"node_id":probe["node_id"],
        "address":probe["verification"]["probe"]["address"],"domain":probe["verification"]["probe"]["domain"]})).collect();
    let native = match (workflow::Publication {
        caddy,
        cleanup,
        leaves,
        dns: dns_changes,
        root_certificate: root.pem().to_owned(),
    })
    .native_input(
        &mut tx,
        workflow::Action::Enable {
            base_url: "https://analytics.orbit".to_owned(),
            probes: native_probes,
        },
        site.clone(),
    )
    .await?
    {
        Ok(native) => native,
        Err(answer) => return Ok(answer),
    };
    let mut firewall_nodes = old_ingress;
    firewall_nodes.extend(&ingress);
    let mut participants = vec![analytics.node_id];
    participants.extend(
        nodes
            .iter()
            .copied()
            .filter(|&node| node != analytics.node_id),
    );
    participants.extend(
        publishers
            .iter()
            .copied()
            .filter(|node| *node != analytics.node_id && !nodes.contains(node)),
    );
    let mut stored = json!({
        "instance_id":instance,"instance_node_id":instance_node,"enabled":true,"assignment_id":analytics.assignment_id,
        "base_url":"https://analytics.orbit","site":site,"previous_binding":previous_binding,"owner":owner,
        "hosts":input.hosts,"tracking_snapshot":old,"dns_node_ids":publishers,
        "tracking":{"publish":changes.publish,"remove":changes.remove,"snapshot":snapshot,
            "certificates":certificate_input,"cleanup":recorded_cleanup,"caddy_node_ids":nodes,"dns_node_ids":publishers,
            "router_node_ids":routers,"ingress_node_ids":ingress,"public_verify_node_ids":ingress,
            "firewall_node_ids":firewall_nodes,"cleanup_caddy_node_ids":cleanup_nodes,"public_verifications":probes},
        "certificates":certificate_input,"participant_node_ids":participants,"native_enable":native
    });
    let signed = signed_available
        && receipt_router == new_router
        && owner.publication == "private"
        && input.hosts == [default_host]
        && input.goals.is_empty()
        && old.is_empty()
        && native["retire_nodes"] == json!([new_router])
        && native["dns"] == json!([]);
    let secret_key = format!("analytics-plausible-{}", uuid::Uuid::new_v4());
    if signed {
        let mut plan = native["retire"].clone();
        for name in ["ingress", "ingress_ports", "awake", "dns", "probes"] {
            plan[name] = json!([]);
        }
        plan["analytics_site"] = site;
        plan["analytics_site"]["address"] = json!(analytics.wireguard_ip);
        plan["analytics_probe"] =
            json!({"domain":input.hosts[0],"address":target_router.wireguard_ip});
        stored["analytics_publication"] = plan;
    } else {
        if laravel::resolve::<orbit_gateway::swamp_vault::VaultTransport>()
            .await
            .is_err()
        {
            return Ok(unavailable());
        }
        stored["execution_secrets"] =
            json!({"plausible_credentials":{"vault":"orbit-control-inputs","key":secret_key}});
    }
    let at = engine::now();
    let write_nodes = json!(
        nodes
            .iter()
            .chain(&publishers)
            .copied()
            .collect::<BTreeSet<_>>()
    );
    let id = tx.query("insert into operations
        (operation_version,kind,target_type,target_id,node_id,input,state,status,sequence,attempts,triggered_by,
            request_id,idempotency_key,idempotency_fingerprint,lock_key,created_at,updated_at,write_nodes)
        values (1,?,'instance',?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?,?,?) returning id")
        .bind(KIND).bind(instance).bind(analytics.node_id).bind(stored.to_string()).bind(request_id)
        .bind(replay.as_ref().map(|value| &value.key)).bind(replay.as_ref().map(|value| &value.fingerprint))
        .bind(signed.then_some(&lock)).bind(&at).bind(&at).bind(write_nodes.to_string()).insert_returning_id().await?
        .ok_or_else(|| invalid("analytics.operation_missing"))?;
    for node in nodes {
        route_publication::acquire(&mut tx, id, node, &at).await?;
    }
    if signed {
        let now = engine::now_ms();
        let state = json!({"swamp_run_id":format!("engine-{id}"),"engine":{
            "owner":"rust","start_pending":true,"admitted_ms":now,"budget_seconds":1800,
            "deadline_ms":now+1_800_000,"receipt_plan":{"kind":KIND,"fence":lock,"steps":{}}
        }});
        tx.query("update operations set state=?,sequence=sequence+1 where id=?")
            .bind(state.to_string())
            .bind(id)
            .statement()
            .await?;
    } else {
        swamp_execution_copies::stage(
            &mut tx,
            id,
            WORKFLOW,
            &[Copy::new(secret_key, &credential_copy.to_string())?],
        )
        .await?;
    }
    firewall_notices::operation(&mut tx, id, true, true).await?;
    let answer = public_http::operation_receipt(&mut tx, id, request_id).await?;
    tx.commit().await?;
    drop(_writer);
    if signed && engine::publish_start(id).await.is_err() {
        tracing::warn!(operation = id, "Analytics enable start remains pending");
    }
    Ok(answer)
}

pub(super) async fn active_analytics(
    tx: &mut AnyTransaction<'_>,
) -> laravel::Result<Option<Analytics>> {
    tx.query("select r.node_id,r.id as assignment_id,n.wireguard_ip from node_roles r join nodes n on n.id=r.node_id
        where r.role='analytics' and r.status='active' and n.status='active' and nullif(n.wireguard_ip,'') is not null
        order by r.id limit 1").select_one_as().await
}

fn missing_role() -> Answer {
    reject(
        StatusCode::CONFLICT,
        "analytics.role_missing",
        "Analytics requires an active analytics role.",
    )
}

async fn supports_receipts(node: i64) -> laravel::Result<bool> {
    let eligible = gateway_db()?.query("select n.id from nodes n where n.id=? and n.status='active' and n.platform='linux'
        and nullif(n.ssh_host_fingerprint,'') is not null and exists (
            select 1 from node_roles r where r.role='router' and r.node_id=n.id and r.status='active')")
        .bind(node).scalar::<i64>().await?;
    if eligible.is_none() {
        return Ok(false);
    }
    let Ok(report) = engine::node_report(node).await else {
        return Ok(false);
    };
    let actions = [
        "account.read",
        "file.read",
        "file.ensure",
        "tls.ensure_csr",
        "ca.trust.ensure",
        "config.apply",
    ];
    let features = ["tls.csr_input", "config.caddy_staged_publication"];
    let all = |field: &str, required: &[&str]| {
        report[field]
            .as_array()
            .is_some_and(|names| required.iter().all(|name| names.contains(&json!(name))))
    };
    Ok(all("actions", &actions) && all("node_targets", &actions) && all("features", &features))
}
