//! Assemble whole-file publication phases for operation-cluster-router-set/unset.
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Value, json};

use crate::route_publication::certificates::RouteLeaf;

#[derive(Default)]
pub(super) struct Render {
    pub(super) before: Option<String>,
    pub(super) prepared: Option<String>,
    pub(super) after: Option<String>,
    pub(super) dns_before: Option<Dns>,
    pub(super) dns_after: Option<Dns>,
    pub(super) scopes: BTreeSet<String>,
}

#[derive(Clone, PartialEq, Serialize)]
pub(super) struct Dns {
    pub(super) records: Value,
    pub(super) catalog: Value,
}

#[derive(Serialize)]
pub(super) struct Connection {
    pub(super) control_node_id: i64,
    pub(super) host: String,
    pub(super) user: String,
    pub(super) port: u16,
    pub(super) identity_file: String,
    pub(super) host_keys: Vec<String>,
    pub(super) account: String,
}

#[derive(Serialize)]
pub(super) struct LanRule {
    pub(super) node_id: i64,
    pub(super) port: u16,
    pub(super) protocol: String,
    pub(super) source: String,
}

#[derive(Serialize)]
pub(super) struct Cleanup {
    pub(super) node_id: i64,
    pub(super) leaf: CleanupLeaf,
}

#[derive(Serialize)]
pub(super) struct CleanupLeaf {
    pub(super) user: String,
    pub(super) scope: String,
}

#[derive(Serialize)]
pub(super) struct Probe {
    pub(super) node_id: i64,
    pub(super) from: i64,
    pub(super) address: String,
    pub(super) domain: String,
}

pub(super) struct Set {
    pub(super) candidate_node: i64,
    pub(super) candidate: Value,
    pub(super) previous_routers: BTreeSet<i64>,
    pub(super) probes: Vec<Probe>,
}

pub(super) struct Publication<'a> {
    pub(super) renders: &'a BTreeMap<i64, Render>,
    pub(super) nodes: &'a BTreeMap<i64, Connection>,
    pub(super) leaves: &'a [&'a RouteLeaf],
    pub(super) root_certificate: &'a str,
    pub(super) lan: &'a [LanRule],
    pub(super) retire_lan: &'a [LanRule],
    pub(super) cleanup: &'a [Cleanup],
}

#[derive(Serialize)]
struct Caddy<'a> {
    node_id: i64,
    content: &'a str,
}

#[derive(Serialize)]
struct DnsAt<'a> {
    node_id: i64,
    #[serde(flatten)]
    row: &'a Dns,
}

pub(super) fn build(input: &Publication<'_>, set: Option<&Set>) -> laravel::Result<Value> {
    let owned_nodes = input.nodes.keys().copied().collect::<BTreeSet<_>>();
    if input.renders.keys().any(|id| !owned_nodes.contains(id))
        || input
            .leaves
            .iter()
            .any(|leaf| !owned_nodes.contains(&leaf.placement.node_id))
        || input
            .lan
            .iter()
            .chain(input.retire_lan)
            .any(|rule| !owned_nodes.contains(&rule.node_id))
        || input
            .cleanup
            .iter()
            .any(|row| !owned_nodes.contains(&row.node_id))
    {
        return Err(crate::engine::fail(
            "Router publication names an unbound Node",
        ));
    }

    let leaves: Vec<_> = input
        .leaves
        .iter()
        .map(|leaf| {
            let scope = &leaf.placement.scope;
            let version = &leaf.version;
            let root = format!("/etc/caddy/orbit-certificates/{scope}");
            json!({
                "node_id": leaf.placement.node_id,
                "scope": scope,
                "domain": leaf.domain,
                "root_hash": leaf.root_hash,
                "directory": format!("{root}/versions/{version}"),
                "current": format!("{root}/current"),
                "target": format!("versions/{version}"),
                "user": leaf.placement.user,
            })
        })
        .collect();
    let mut early = Vec::new();
    let mut late = Vec::new();
    let mut trust = Vec::new();
    for (index, leaf) in input.leaves.iter().enumerate() {
        let scope = &leaf.placement.scope;
        let node = leaf.placement.node_id;
        if !trust.contains(&node) {
            trust.push(node);
        }
        let in_use = !scope.ends_with("-hostname-change")
            && input
                .renders
                .get(&node)
                .is_some_and(|render| render.scopes.contains(scope));
        if in_use {
            late.push(index);
        } else {
            early.push(index);
        }
    }

    let mut publish = Vec::new();
    let mut restore = Vec::new();
    let mut retire = Vec::new();
    let mut dns = Vec::new();
    let mut dns_before = Vec::new();
    for (&node_id, render) in input.renders {
        if let Some(content) = render
            .prepared
            .as_deref()
            .filter(|_| render.prepared != render.before)
        {
            publish.push(Caddy { node_id, content });
            if let Some(content) = render.before.as_deref() {
                restore.push(Caddy { node_id, content });
            }
        }
        if let Some(content) = render.after.as_deref().filter(|_| {
            render.after != render.prepared
                && set.is_none_or(|set| set.previous_routers.contains(&node_id))
        }) {
            retire.push(Caddy { node_id, content });
        }
        if let Some(row) = render
            .dns_after
            .as_ref()
            .filter(|_| render.dns_after != render.dns_before)
        {
            dns.push(DnsAt { node_id, row });
            if let Some(row) = render.dns_before.as_ref() {
                dns_before.push(DnsAt { node_id, row });
            }
        }
    }
    let root = if leaves.is_empty() {
        ""
    } else {
        input.root_certificate
    };
    let common = json!({"leaves":leaves,"leaf_indexes":(0..leaves.len()).collect::<Vec<_>>(),
        "root_certificate":root,"nodes":input.nodes});
    let phase = |caddy: &[Caddy<'_>], indexes: &[usize]| {
        let active_trust = if indexes.is_empty() {
            &[][..]
        } else {
            trust.as_slice()
        };
        let site_nodes: BTreeSet<i64> = active_trust
            .iter()
            .copied()
            .chain(caddy.iter().map(|site| site.node_id))
            .chain(
                indexes
                    .iter()
                    .map(|&index| input.leaves[index].placement.node_id),
            )
            .collect();
        let mut data = common.clone();
        let object = data.as_object_mut().expect("phase common is an object");
        for key in [
            "acl",
            "links",
            "php_files",
            "php_tests",
            "php_reloads",
            "url_lines",
            "env_files",
            "lan",
        ] {
            object.insert(key.into(), json!([]));
        }
        object.insert("trust".into(), json!(active_trust));
        object.insert("caddy".into(), json!(caddy));
        object.insert("leaf_indexes".into(), json!(indexes));
        object.insert("site_nodes".into(), json!(site_nodes));
        (data, site_nodes)
    };
    let (retire_step, mut retire_nodes) = phase(&retire, &late);
    let firewall_nodes: BTreeSet<_> = input.retire_lan.iter().map(|rule| rule.node_id).collect();
    let check_nodes: BTreeSet<_> = retire_nodes.union(&firewall_nodes).copied().collect();
    retire_nodes.extend(firewall_nodes.iter().copied());
    retire_nodes.extend(input.cleanup.iter().map(|row| row.node_id));

    let fields = if let Some(set) = set {
        json!({
            "candidate":[{"node_id":set.candidate_node,"intent":set.candidate}],
            "lan_present":input.lan,
            "publish":phase(&publish, &early).0,
            "probes":set.probes,
            "dns":dns,
            "grace":if dns.is_empty() { json!([]) } else { json!([{"seconds":31}]) },
            "select":if dns.is_empty() { json!([]) } else { json!([{"records":dns.len()}]) },
            "retire":retire_step,
            "cleanup":input.cleanup,
            "lan_absent":input.retire_lan,
            "retire_nodes":retire_nodes,
            "restore":phase(&restore, &[]).0,
            "restore_lan":input.lan,
            "restore_dns_plan":{"dns":dns_before,"nodes":input.nodes},
        })
    } else {
        json!({
            "retire":retire_step,
            "cleanup":input.cleanup,
            "lan_absent":[],
            "retire_nodes":retire_nodes,
            "lan_remove":input.retire_lan,
            "ingress_close":[],
            "firewall_nodes":firewall_nodes,
            "check_nodes":check_nodes,
        })
    };
    let mut plan = common;
    plan.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    Ok(plan)
}

pub(super) struct NativeAdmission<'a> {
    pub(super) cluster: i64,
    pub(super) node: i64,
    pub(super) request_id: &'a str,
    pub(super) key: Option<&'a str>,
    pub(super) fingerprint: Option<&'a str>,
    pub(super) input: &'a Value,
    pub(super) unset: bool,
}

/// The native run acquires publication holds at its publication step. Persist the
/// complete writer set at admission so an engine Route update cannot start beside it.
pub(super) async fn admit_native(
    tx: &mut laravel::db::AnyTransaction<'_>,
    admission: &NativeAdmission<'_>,
) -> laravel::Result<Result<i64, crate::activity_http::Answer>> {
    use crate::activity_http::error;
    use laravel::axum::http::StatusCode;

    if admission.input["cluster_router"]["cluster_id"] != admission.cluster
        || !admission.input["cluster_router_plan"].is_object()
    {
        return Err(crate::engine::fail(
            "Router publication is not bound to the admitted Cluster",
        ));
    }
    let (kind, workflow) = if admission.unset {
        ("cluster.router_unset", "operation-cluster-router-unset")
    } else {
        ("cluster.router_set", "operation-cluster-router")
    };
    if tx
        .query("select 1 from deprecated_operation_versions where kind=? and version=1")
        .bind(kind)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "operation.version_deprecated",
            "This Gateway cannot admit the selected Operation version.",
            json!({}),
        )));
    }

    let beside = tx
        .query(
            "select id from operations where kind in ('route.update','route.destroy')
         and status in ('queued','running','waiting')
         and json_extract(state,'$.engine.owner') = 'rust'
         and json_extract(state,'$.swamp_run_id') = 'engine-' || id
         order by id limit 1",
        )
        .scalar::<i64>()
        .await?;
    if let Some(id) = beside {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.publication_held",
            "An engine-run Route update writes a Node of this Route write.",
            json!({"operation_id":id}),
        )));
    }

    let mut nodes = BTreeSet::new();
    collect_writer_nodes(admission.input, &mut nodes);
    let at = crate::firewall::now();
    let id = tx.query("insert into operations
        (operation_version,child_versions,kind,target_type,target_id,node_id,input,write_nodes,state,
         status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,'[]',?,'cluster_router',?,?,?,?,'[]','queued',1,0,'operator',?,?,?,?,?) returning id")
        .bind(kind).bind(admission.cluster).bind(admission.node)
        .bind(admission.input.to_string()).bind(json!(nodes).to_string())
        .bind(admission.request_id).bind(admission.key).bind(admission.fingerprint)
        .bind(&at).bind(&at).insert_returning_id().await?
        .ok_or_else(|| crate::engine::fail("Router admission vanished"))?;
    crate::firewall_notices::operation(tx, id, true, true).await?;

    let plan = &admission.input["cluster_router_plan"];
    if admission.unset && plan["check_nodes"].as_array().is_some_and(Vec::is_empty) {
        let state = json!({"swamp_start":{"key":format!("operation:{id}"),"workflow":workflow}});
        let result = json!({"ready":true,"selected":true,"cleanup_complete":true});
        tx.query("update operations set status='succeeded',sequence=2,state=?,result=?,started_at=?,finished_at=?,updated_at=? where id=?")
            .bind(state.to_string()).bind(result.to_string()).bind(&at).bind(&at).bind(&at).bind(id)
            .statement().await?;
        let old_nodes = admission.input["cluster_router"]["old_nodes"]
            .as_array()
            .ok_or_else(|| crate::engine::fail("Router unset has no bound assignment list"))?;
        for old in old_nodes {
            let assignment = old["assignment_id"]
                .as_i64()
                .ok_or_else(|| crate::engine::fail("Router unset has an invalid assignment"))?;
            tx.query("delete from node_roles where id=? and cluster_id=? and role='router'")
                .bind(assignment)
                .bind(admission.cluster)
                .statement()
                .await?;
        }
        crate::firewall_notices::operation(tx, id, false, true).await?;
    } else {
        crate::firewall_swamp::start(tx, id, admission.node, Some(workflow)).await?;
    }
    Ok(Ok(id))
}

fn collect_writer_nodes(value: &Value, nodes: &mut BTreeSet<i64>) {
    if let Some(map) = value.as_object() {
        for (key, child) in map {
            if let Some(rows) = child.as_array() {
                match key.as_str() {
                    "site_nodes" | "edge_nodes" | "retire_nodes" | "dns_node_ids" => {
                        nodes.extend(rows.iter().filter_map(Value::as_i64));
                    }
                    "dns" | "publications" => nodes.extend(
                        rows.iter()
                            .filter(|row| key == "dns" || row["serves_routes"] == true)
                            .filter_map(|row| row["node_id"].as_i64()),
                    ),
                    _ => {}
                }
            }
            collect_writer_nodes(child, nodes);
        }
    } else if let Some(items) = value.as_array() {
        for item in items {
            collect_writer_nodes(item, nodes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection(host: &str) -> Connection {
        Connection {
            control_node_id: 1,
            host: host.into(),
            user: "orbit".into(),
            port: 22,
            identity_file: "/etc/orbit/swamp-role-worker/ssh-identity".into(),
            host_keys: vec!["ssh-ed25519 fixture".into()],
            account: "orbit".into(),
        }
    }

    #[test]
    fn router_workflow_writes_whole_caddyfiles_and_retains_restore_bytes() -> laravel::Result<()> {
        let renders = BTreeMap::from([
            (
                2,
                Render {
                    before: Some("old router".into()),
                    prepared: Some("old router".into()),
                    after: Some("old router retired".into()),
                    ..Render::default()
                },
            ),
            (
                3,
                Render {
                    before: Some("old workload".into()),
                    prepared: Some("candidate ready".into()),
                    after: Some("candidate ready".into()),
                    ..Render::default()
                },
            ),
        ]);
        let nodes = BTreeMap::from([(2, connection("10.44.0.2")), (3, connection("10.44.0.3"))]);
        let input = Publication {
            renders: &renders,
            nodes: &nodes,
            leaves: &[],
            root_certificate: "",
            lan: &[],
            retire_lan: &[],
            cleanup: &[],
        };
        let plan = build(
            &input,
            Some(&Set {
                candidate_node: 3,
                candidate: json!({"node_id":3}),
                previous_routers: BTreeSet::from([2]),
                probes: vec![],
            }),
        )?;
        assert_eq!(
            plan["publish"]["caddy"],
            json!([{"node_id":3,"content":"candidate ready"}])
        );
        assert_eq!(
            plan["restore"]["caddy"],
            json!([{"node_id":3,"content":"old workload"}])
        );
        assert_eq!(
            plan["retire"]["caddy"],
            json!([{"node_id":2,"content":"old router retired"}])
        );
        assert_eq!(plan["retire_nodes"], json!([2]));
        assert_eq!(plan["grace"], json!([]));
        let unset = build(&input, None)?;
        assert_eq!(unset["check_nodes"], json!([2]));
        assert_eq!(unset["retire"]["caddy"], plan["retire"]["caddy"]);
        Ok(())
    }

    #[tokio::test]
    async fn unset_records_no_run_only_when_there_are_no_check_nodes() -> laravel::Result<()> {
        use laravel::{
            config::database::{ConnectionConfig, Database},
            db::DatabaseManager,
        };
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        for statement in [
            "create table operations (id integer primary key, operation_version integer, child_versions text, kind text,
                target_type text,target_id integer,node_id integer,input text,write_nodes text,state text,status text,sequence integer,
                attempts integer,triggered_by text,request_id text,idempotency_key text,idempotency_fingerprint text,created_at text,
                updated_at text,started_at text,finished_at text,result text,current_step text)",
            "create table node_roles (id integer primary key, cluster_id integer, role text)",
            "create table deprecated_operation_versions (kind text, version integer)",
            "create table rust_firewall_starts (operation_id integer)",
            "create table rust_firewall_notices (type text, fleet integer, notice text)",
            "insert into node_roles values (7,2,'router'),(8,3,'router')",
        ] {
            tx.query(statement).statement().await?;
        }

        for (cluster, assignment, checks) in [(2, 7, vec![]), (3, 8, vec![1])] {
            let input = json!({
                "cluster_router":{"cluster_id":cluster,"old_nodes":[{"assignment_id":assignment}]},
                "cluster_router_plan":{"check_nodes":checks,"retire_nodes":checks},
            });
            assert!(
                admit_native(
                    &mut tx,
                    &NativeAdmission {
                        cluster,
                        node: 1,
                        request_id: "fixture",
                        key: None,
                        fingerprint: None,
                        input: &input,
                        unset: true,
                    }
                )
                .await?
                .is_ok()
            );
        }
        assert_eq!(
            tx.query("select status from operations where id = ?")
                .bind(1i64)
                .scalar::<String>()
                .await?
                .as_deref(),
            Some("succeeded")
        );
        assert_eq!(
            tx.query("select status from operations where id = ?")
                .bind(2i64)
                .scalar::<String>()
                .await?
                .as_deref(),
            Some("queued")
        );
        assert_eq!(
            tx.query("select id from node_roles")
                .scalar::<i64>()
                .await?,
            Some(8)
        );
        assert_eq!(
            tx.query("select operation_id from rust_firewall_starts")
                .scalar::<i64>()
                .await?,
            Some(2)
        );
        Ok(())
    }
}
