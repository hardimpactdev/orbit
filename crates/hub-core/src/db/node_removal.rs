//! Orbit's node removal policy: the records that refuse a node's removal, the claim a removal holds while its agent
//! stops, and the delete that ends it. The schema enforces the same guards (`nodes` refuses a delete while one of its
//! records is there, and a claimed node takes no new ones), so no removal can take a record along.

use chrono::{DateTime, Utc};
use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE};

use super::{Result, sql, ts};
use crate::{
    realtime::{self, Record},
    validation::domain::{CADDY_ROLES, PUBLIC_ROLES},
};

/// Why a node cannot be removed: an Orbit error code and its message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: &'static str,
}

const fn refusal(code: &'static str, message: &'static str) -> Refusal {
    Refusal { code, message }
}

/// The first guard `node` fails, in Orbit's order, or None. An `offline` removal deletes the node's own Processes
/// (none of an Instance's: the node can own no Instance) with the node, so they do not refuse it.
pub async fn refusal_for(node: &str, offline: bool) -> Result<Option<Refusal>> {
    let owns = async |query: &'static str| -> Result<bool> {
        Ok(sql(query)?.bind(node).scalar::<i64>().await?.unwrap_or(0) > 0)
    };
    if owns("SELECT EXISTS (SELECT 1 FROM instances WHERE node = (SELECT id FROM nodes WHERE name = ?1) OR worker_node = (SELECT id FROM nodes WHERE name = ?1))").await? {
        return Ok(Some(refusal(
            "node.has_instances",
            "The Node still owns Instances.",
        )));
    }
    if owns("SELECT EXISTS (SELECT 1 FROM database_servers WHERE node = (SELECT id FROM nodes WHERE name = ?1))").await? {
        return Ok(Some(refusal(
            "node.has_database_servers",
            "Remove the Node Database servers first.",
        )));
    }
    // Protected roles (the Hub's, `vpn` and the `dns` next to it) forbid removal when the role is `active` or the node has
    // ever checked in (`Node::has_checked_in`). A failed enrollment on a node that never checked in
    // can still be cleaned up with `offline` and `force`.
    let holds_the_hub_role = sql("SELECT EXISTS (
             SELECT 1 FROM node_roles r JOIN nodes n ON n.id = r.node
             WHERE r.node = (SELECT id FROM nodes WHERE name = ?1) AND r.role IN (?2, ?3)
               AND (
                 r.status = 'active'
                 OR n.seal_key IS NOT NULL
                 OR n.version IS NOT NULL
               )
         )")?
    .bind(node)
    .bind(HUB_ROLE)
    .bind(LEGACY_HUB_ROLE)
    .scalar::<i64>()
    .await?;
    if holds_the_hub_role.unwrap_or(0) > 0 {
        return Ok(Some(refusal(
            "node.hub_removal_forbidden",
            "The Hub Node cannot be removed.",
        )));
    }
    if owns(
        "SELECT EXISTS (
             SELECT 1 FROM node_roles r JOIN nodes n ON n.id = r.node
             WHERE r.node = (SELECT id FROM nodes WHERE name = ?1) AND r.role IN ('vpn', 'dns')
               AND (
                 r.status = 'active'
                 OR n.seal_key IS NOT NULL
                 OR n.version IS NOT NULL
               )
         )",
    )
    .await?
    {
        return Ok(Some(refusal(
            "node.vpn_removal_forbidden",
            "The vpn Node cannot be removed.",
        )));
    }
    if owns("SELECT EXISTS (SELECT 1 FROM routes WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND mailpit = 0)").await? {
        return Ok(Some(refusal(
            "node.has_routes",
            "The Node is still referenced by Routes.",
        )));
    }
    if owns("SELECT EXISTS (SELECT 1 FROM firewall_rules WHERE node = (SELECT id FROM nodes WHERE name = ?1))").await? {
        return Ok(Some(refusal(
            "node.has_firewall_rules",
            "The Node still owns firewall rules.",
        )));
    }
    if owns("SELECT EXISTS (SELECT 1 FROM schedules WHERE node = (SELECT id FROM nodes WHERE name = ?1))").await? {
        return Ok(Some(refusal(
            "node.has_schedules",
            "Remove the Node's Schedules first.",
        )));
    }
    if owns("SELECT EXISTS (SELECT 1 FROM instance_node_service_targets WHERE node = (SELECT id FROM nodes WHERE name = ?1))").await? {
        return Ok(Some(refusal(
            "node.has_attached_services",
            "Detach the Node's services from their Instances first.",
        )));
    }
    if !offline && owns("SELECT EXISTS (SELECT 1 FROM processes WHERE node = (SELECT id FROM nodes WHERE name = ?1))").await? {
        return Ok(Some(refusal(
            "node.has_processes",
            "The Node still owns Processes.",
        )));
    }
    if !super::clusters::referencing_node(node).await?.is_empty() {
        return Ok(Some(refusal(
            "node.has_cluster",
            "Detach the Node from its Cluster and clear any Router assignment first.",
        )));
    }
    Ok(None)
}

/// The first guard removing `role` from `node` fails, or None: Orbit's role removal refusals. An app role refuses while
/// the node owns Instances of its kind, the database role while its database server is recorded, the last Caddy role while
/// the node serves Routes, and the last role that admits public visitors while it serves public ones.
pub async fn role_refusal(node: &str, role: &str) -> Result<Option<Refusal>> {
    let kind = match role {
        "app-dev" => Some("development"),
        "app-prod" => Some("production"),
        _ => None,
    };
    if let Some(kind) = kind
        && sql("SELECT EXISTS (SELECT 1 FROM instances WHERE (node = (SELECT id FROM nodes WHERE name = ?1) OR worker_node = (SELECT id FROM nodes WHERE name = ?1)) AND kind = ?2)")?
            .bind(node)
            .bind(kind)
            .scalar::<i64>()
            .await?
            .unwrap_or(0)
            > 0
    {
        return Ok(Some(refusal(
            "instance.host_busy",
            "The role cannot be removed while its Node owns Instances.",
        )));
    }
    if role == "database"
        && sql("SELECT EXISTS (SELECT 1 FROM database_servers WHERE node = (SELECT id FROM nodes WHERE name = ?1))")?
            .bind(node)
            .scalar::<i64>()
            .await?
            .unwrap_or(0)
            > 0
    {
        return Ok(Some(refusal(
            "node.has_database_servers",
            "Remove the Node Database servers first.",
        )));
    }
    if CADDY_ROLES.contains(&role) {
        let held = super::get_node(node).await?.map(|node| node.roles);
        let stays = |roles: &[&str]| {
            held.iter().flatten().any(|other| {
                other.status == "active"
                    && other.role != role
                    && roles.contains(&other.role.as_str())
            })
        };
        let others = stays(&CADDY_ROLES);
        let routes = sql("SELECT EXISTS (SELECT 1 FROM routes WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND mailpit = 0)")?
            .bind(node)
            .scalar::<i64>()
            .await?
            .unwrap_or(0)
            > 0;
        if !others
            && super::clusters::for_member(node)
                .await?
                .is_some_and(|cluster| {
                    (cluster.state == super::clusters::State::Active
                        || cluster
                            .router_status
                            .as_deref()
                            .is_some_and(|status| status != "active"))
                        && (cluster.router.as_deref() == Some(node)
                            || cluster.retiring_router.as_deref() == Some(node))
                })
        {
            return Ok(Some(refusal(
                "node.has_cluster",
                "The last Caddy role serves the Cluster Router. Deactivate the Cluster first.",
            )));
        }
        if routes && !others {
            return Ok(Some(refusal(
                "node.has_routes",
                "The role serves the Node's Routes. Remove them first.",
            )));
        }
        // Caddy stays with `mail-dev`, and the web ports close all the same.
        if PUBLIC_ROLES.contains(&role)
            && !stays(&PUBLIC_ROLES)
            && sql(
                "SELECT EXISTS (SELECT 1 FROM routes WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND publication = 'public')",
            )?
            .bind(node)
            .scalar::<i64>()
            .await?
            .unwrap_or(0)
                > 0
        {
            return Ok(Some(refusal(
                "node.has_routes",
                "The role serves the Node's public Routes. Remove them or make them private first.",
            )));
        }
    }
    if role == "ingress"
        && sql("SELECT EXISTS (
                SELECT 1 FROM routes r
                JOIN route_edge_caches ec ON ec.route_id = r.id
                WHERE r.node = (SELECT id FROM nodes WHERE name = ?1)
            )")?
        .bind(node)
        .scalar::<i64>()
        .await?
        .unwrap_or(0)
            > 0
    {
        return Ok(Some(refusal(
            "node.has_routes",
            "The ingress role serves edge-cached Routes. Disable edge caching or remove them first.",
        )));
    }
    Ok(None)
}

/// Checks the guards again and, when they pass, claims `node` for its removal, in one transaction: from then on no
/// record can be placed on it, so the delete that ends the removal cannot fail. Claiming a node already claimed (a
/// removal that ran before and stopped) holds it on.
pub async fn claim(node: &str, offline: bool, now: DateTime<Utc>) -> Result<Option<Refusal>> {
    crate::db::transaction(async |_| {
        if let Some(refused) = refusal_for(node, offline).await? {
            return Ok(Some(refused));
        }
        sql("INSERT INTO node_removals (node, created_at) VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2) ON CONFLICT (node) DO NOTHING")?
            .bind(node)
            .bind(ts(now))
            .statement()
            .await?;
        super::bus_access::changed().await?;
        Ok(None)
    })
    .await
}

/// Frees `node` from its removal claim, when the removal fails before the node is deleted.
pub async fn release(node: &str) -> Result<()> {
    sql("DELETE FROM node_removals WHERE node = (SELECT id FROM nodes WHERE name = ?1)")?
        .bind(node)
        .statement()
        .await?;
    super::bus_access::changed().await
}

/// Whether `node` is claimed by a removal.
pub async fn claimed(node: &str) -> Result<bool> {
    Ok(
        sql("SELECT EXISTS (SELECT 1 FROM node_removals WHERE node = (SELECT id FROM nodes WHERE name = ?1))")?
            .bind(node)
            .scalar::<i64>()
            .await?
            .unwrap_or(0)
            > 0,
    )
}

/// Deletes `node` with its own configuration (including its Mailpit Route), and for an
/// `offline` removal its own Processes, in one transaction. Any other record it still owns refuses the delete.
pub async fn delete(node: &str, offline: bool) -> Result<bool> {
    crate::db::transaction(async |_| {
        if offline {
            let gone = sql(concat!(
                "DELETE FROM processes WHERE node = (SELECT id FROM nodes WHERE name = ?1)",
                realtime::process_deleted_returning!()
            ))?
            .bind(node)
            .select()
            .await?;
            realtime::processes_deleted_rows(&gone).await?;
        }
        for route in super::routes::mailpit_on(node).await? {
            super::routes::delete(route.id).await?;
        }
        super::conn::release_node_ports(node).await?;
        super::vpn::delete_node_overrides(node).await?;
        // A rollback (a record the node still owns) drops the queued event with the delete.
        realtime::deleted(Record::Node(node)).await?;
        let address: Option<String> = sql("SELECT wireguard_ip FROM nodes WHERE name = ?1")?
            .bind(node)
            .scalar::<Option<String>>()
            .await?
            .flatten();
        let gone = sql("DELETE FROM nodes WHERE name = ?1")?
            .bind(node)
            .delete()
            .await?;
        if let Some(address) = address {
            super::address_waits::freed(&address, None).await?;
        }
        super::firewall::lan_changed(super::firewall::Lan::Peers).await?;
        Ok(gone > 0)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn exec(query: &'static str) -> Result<()> {
        sql(query)?.statement().await?;
        Ok(())
    }

    const RULE: &str = "INSERT INTO firewall_rules (node, action, port, protocol, source, status, drift, created_at, updated_at)
         VALUES ((SELECT id FROM nodes WHERE name = 'n'), 'allow', '22', 'tcp', 'any', 'active', 'in_sync', 't', 't')";

    /// The schema refuses a node's delete while it owns a record, so nothing goes by cascade.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_with_records_cannot_be_deleted() {
        crate::db::insert_node("n", "h", &[], Utc::now())
            .await
            .unwrap();
        exec(RULE).await.unwrap();
        let refused = exec("DELETE FROM nodes WHERE name = 'n'").await;
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("node.has_firewall_rules")
        );
        assert!(crate::db::get_node("n").await.unwrap().is_some());
    }

    /// A claimed node takes no new record, placed or moved there, so the delete that ends its removal cannot fail.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_claimed_node_takes_no_record() {
        for name in ["n", "m"] {
            crate::db::insert_node(name, "h", &[], Utc::now())
                .await
                .unwrap();
        }
        assert_eq!(claim("n", false, Utc::now()).await.unwrap(), None);
        assert!(claimed("n").await.unwrap());
        let refused = exec(RULE).await;
        assert!(refused.unwrap_err().to_string().contains("node.removing"));
        exec("INSERT INTO firewall_rules (node, action, port, protocol, source, status, drift, created_at, updated_at)
              VALUES ((SELECT id FROM nodes WHERE name = 'm'), 'allow', '22', 'tcp', 'any', 'active', 'in_sync', 't', 't')")
            .await
            .unwrap();
        let moved =
            exec("UPDATE firewall_rules SET node = (SELECT id FROM nodes WHERE name = 'n')").await;
        assert!(moved.unwrap_err().to_string().contains("node.removing"));
        // A second claim, as a resumed removal makes, holds on.
        assert_eq!(claim("n", false, Utc::now()).await.unwrap(), None);
        assert!(delete("n", false).await.unwrap());
        assert!(!claimed("n").await.unwrap());
        // A node that owns a record is not claimed.
        assert_eq!(
            claim("m", false, Utc::now()).await.unwrap().unwrap().code,
            "node.has_firewall_rules"
        );
        assert!(!claimed("m").await.unwrap());
    }

    /// Removing a node or deleting an instance cleans up any `conn_port_reservations` rows
    /// referencing it, and startup orphan cleanup drops reservations targeting vanished nodes.
    #[laravel::test(app = crate::testing::testing)]
    async fn node_and_instance_delete_release_conn_port_reservations() {
        let now = Utc::now();
        for name in ["src", "dst", "other"] {
            crate::db::insert_node(name, "10.0.0.1", &[], now)
                .await
                .unwrap();
        }
        let proj = crate::db::projects::insert_project(
            &crate::db::projects::ProjectFields {
                name: "App".into(),
                slug: "app".into(),
                code: "APP".into(),
                kind: "laravel-app".into(),
                repository_url: Some("https://github.com/a/app".into()),
                repository_identity: None,
                source_access: "public".into(),
                default_branch: Some("main".into()),
                root: None,
                node: None,
                instructions: None,
                mail: orbit_proto::DevelopmentMail::default(),
                php_version: None,
                bun_version: None,
            },
            now,
        )
        .await
        .unwrap();
        let inst = crate::db::instances::insert(
            &crate::db::instances::NewInstance {
                project_id: proj.id,
                node: "dst".into(),
                worker_node: None,
                name: "default".into(),
                branch: Some("main".into()),
                root: None,
                domain: None,
                source_instance_id: None,
                environment: serde_json::Map::new(),
            },
            now,
        )
        .await
        .unwrap();

        // Hold ports on `src` (the removed node) and `other` (kept node).
        assert!(
            crate::db::conn::hold_port(inst.id, "src", 3800, now)
                .await
                .unwrap()
        );
        assert!(
            crate::db::conn::hold_port(inst.id, "other", 3801, now)
                .await
                .unwrap()
        );

        // Removing `src` releases only `src`'s reservation.
        assert!(delete("src", true).await.unwrap());
        assert_eq!(
            crate::db::conn::held_ports(inst.id).await.unwrap(),
            vec![("other".to_owned(), 3801)]
        );

        // Orphaned reservation for a non-existent node is swept on startup recovery.
        sql("INSERT INTO conn_port_reservations (node, port, instance_id, created_at) VALUES (?1, 3802, ?2, ?3)")
            .unwrap()
            .bind(crate::node_id::NodeId::new().to_string())
            .bind(inst.id)
            .bind(ts(now))
            .statement()
            .await
            .unwrap();
        crate::db::conn::release_orphaned_node_ports()
            .await
            .unwrap();
        assert_eq!(
            crate::db::conn::held_ports(inst.id).await.unwrap(),
            vec![("other".to_owned(), 3801)]
        );

        // Deleting the instance releases all remaining reservations.
        crate::db::instances::delete(inst.id).await.unwrap();
        assert!(
            crate::db::conn::held_ports(inst.id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Removing a node deletes its imported private DNS overrides while keeping global, peer, and other nodes' records.
    #[laravel::test(app = crate::testing::testing)]
    async fn removing_a_node_deletes_its_private_dns_overrides() {
        let now = Utc::now();
        for name in ["gone", "kept"] {
            crate::db::insert_node(name, "h", &[], now).await.unwrap();
        }
        crate::db::vpn::insert_peer(
            &crate::db::vpn::Peer {
                name: "peer".into(),
                address: "10.44.0.20".parse().unwrap(),
                public_key: "k".into(),
            },
            now,
        )
        .await
        .unwrap();
        for (name, requester) in [
            ("global.orbit", ""),
            ("reverb.orbit", "gone"),
            ("reverb.orbit", "kept"),
            ("reverb.orbit", "peer"),
        ] {
            crate::testing::seed_private_dns_record("record", name, "10.44.0.3", requester).await;
        }

        assert!(delete("gone", false).await.unwrap());

        let remaining: Vec<String> = crate::db::vpn::imported()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.requester)
            .collect();
        assert_eq!(remaining, vec!["", "kept", "peer"]);
    }
}
