use std::net::Ipv4Addr;

use laravel::db::AnyTransaction;

use crate::route_engine::invalid;

#[derive(laravel::db::FromRow)]
struct RouterRole {
    node_id: i64,
    status: String,
    failed_step: Option<String>,
    error_code: Option<String>,
    wireguard_ip: Option<String>,
    lan_ip: Option<String>,
}

pub(super) struct SecondaryRouter {
    pub node: i64,
    pub wireguard: Ipv4Addr,
    pub upstream: String,
}

/// A replacement can serve alongside the active Router while private DNS or
/// cached traffic still points at either placement.
pub(super) async fn secondary(
    tx: &mut AnyTransaction<'_>,
    cluster: Option<i64>,
) -> laravel::Result<Vec<SecondaryRouter>> {
    let Some(cluster) = cluster else {
        return Ok(Vec::new());
    };
    let roles = tx
        .query(
            "select r.node_id,r.status,r.failed_step,r.error_code,n.wireguard_ip,n.lan_ip
         from node_roles r join nodes n on n.id=r.node_id
         where r.role='router' and r.cluster_id=? order by r.id",
        )
        .bind(cluster)
        .select_as::<RouterRole>()
        .await?;
    let active_rank = roles
        .iter()
        .rfind(|role| role.status == "active")
        .and_then(|role| role.failed_step.as_deref())
        .and_then(rank);
    let mut secondaries = Vec::new();
    for role in roles {
        if !serves(&role, active_rank) {
            continue;
        }
        let Some(address) = role.wireguard_ip.filter(|address| !address.is_empty()) else {
            continue;
        };
        let wireguard = address
            .parse()
            .map_err(|_| invalid("caddy.listen_unavailable"))?;
        let upstream = role
            .lan_ip
            .filter(|address| !address.is_empty())
            .unwrap_or(address);
        secondaries.push(SecondaryRouter {
            node: role.node_id,
            wireguard,
            upstream,
        });
    }
    Ok(secondaries)
}

fn serves(role: &RouterRole, active_rank: Option<u8>) -> bool {
    if role.status == "removing" {
        return role.failed_step.is_none() && active_rank.is_some_and(|rank| rank >= 6);
    }
    if !matches!(role.status.as_str(), "provisioning" | "failed") {
        return false;
    }
    let Some(step) = &role.failed_step else {
        return false;
    };
    let Some(rank) = rank(step) else {
        return false;
    };
    if step.starts_with("rollback:") {
        return role.status == "provisioning";
    }
    if role.error_code.is_none() {
        rank >= 3
    } else {
        rank > 5
    }
}

fn rank(step: &str) -> Option<u8> {
    Some(match step.strip_prefix("rollback:").unwrap_or(step) {
        "router-certificate" => 1,
        "firewall-policy" => 2,
        "workload-verify" => 3,
        "router-caddy" => 4,
        "dns-publication" => 5,
        "database" => 6,
        "cleanup" => 7,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_sites_follow_the_publication_and_restore_checkpoints() {
        let mut role = RouterRole {
            node_id: 7,
            status: "provisioning".to_owned(),
            failed_step: Some("firewall-policy".to_owned()),
            error_code: None,
            wireguard_ip: None,
            lan_ip: None,
        };
        assert!(!serves(&role, None));
        role.failed_step = Some("workload-verify".to_owned());
        assert!(serves(&role, None));
        role.failed_step = Some("rollback:router-certificate".to_owned());
        assert!(serves(&role, None));
        role.status = "failed".to_owned();
        assert!(!serves(&role, None));
        role.status = "removing".to_owned();
        role.failed_step = None;
        assert!(!serves(&role, Some(5)));
        assert!(serves(&role, Some(6)));
    }
}
