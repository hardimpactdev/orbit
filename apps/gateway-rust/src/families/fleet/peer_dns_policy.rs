//! Capture private DNS routing from the committed Gateway topology.

use std::{collections::BTreeSet, net::IpAddr};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct StoredNode {
    dns_server_override: Option<String>,
    wireguard_public_key: String,
}

pub(super) async fn intent(
    tx: &mut AnyTransaction<'_>,
    node: i64,
) -> laravel::Result<Result<Value, Answer>> {
    let Some(stored) = tx.query("select dns_server_override,wireguard_public_key from nodes n
        where id = ? and platform = 'linux' and status = 'active'
        and coalesce(wireguard_ip,'') != '' and coalesce(wireguard_public_key,'') != ''
        and coalesce(ssh_host_fingerprint,'') != ''
        and exists (select 1 from node_roles r where r.node_id = n.id and r.role != 'agent')
        and not exists (select 1 from node_roles r where r.node_id = n.id and r.role in ('vpn','gateway'))")
        .bind(node).select_one_as::<StoredNode>().await? else {
        return Ok(Err(invalid("vpn.peer_dns_unmanaged", "The Node does not use the managed peer DNS policy.")));
    };
    let default = crate::firewall_desired::setting(tx, "gateway", 0, "vpn.dns_server").await?;
    let hub = tx
        .query(
            "select wireguard_ip from nodes n
        where exists (select 1 from node_roles r where r.node_id = n.id and r.role = 'vpn')
        order by n.id limit 1",
        )
        .scalar::<Option<String>>()
        .await?
        .flatten();
    let Some(server) = stored.dns_server_override.or(default).or(hub) else {
        return Ok(Err(invalid(
            "vpn.configuration_invalid",
            "The DNS server is invalid.",
        )));
    };
    let Ok(ip) = server.parse::<IpAddr>() else {
        return Ok(Err(invalid(
            "vpn.configuration_invalid",
            "The DNS server is invalid.",
        )));
    };
    let subnet = crate::firewall_desired::setting(tx, "gateway", 0, "vpn.subnet")
        .await?
        .unwrap_or_else(|| "10.44.0.0/24".into());
    let (_, _, start, end) = crate::firewall_desired::subnet(&subnet)
        .map_err(|_| crate::engine::fail("Stored VPN subnet is invalid"))?;
    if !matches!(ip, IpAddr::V4(ip) if (start + 1..end).contains(&u32::from(ip))) {
        return Ok(Err(invalid(
            "vpn.configuration_invalid",
            "The private DNS server must be a usable address in the WireGuard subnet.",
        )));
    }

    let default_domain = crate::firewall_desired::setting(tx, "gateway", 0, "vpn.domain")
        .await?
        .unwrap_or_else(|| "orbit".into());
    let mut names = tx
        .query(
            "select tld as domain from clusters where tld is not null
        union all select tld from nodes where tld is not null
        union all select domain from routes where publication = 'private' and domain is not null",
        )
        .select_as::<(String,)>()
        .await?
        .into_iter()
        .map(|(domain,)| domain)
        .collect::<Vec<_>>();
    names.extend([default_domain, "orbit".into()]);
    let Some(domains) = domains(names) else {
        return Ok(Err(invalid(
            "vpn.peer_dns_policy_invalid",
            "The private DNS routing domains are invalid or exceed the 512-domain limit.",
        )));
    };
    let ssh = match crate::firewall_swamp::capture_ssh(tx, node).await? {
        Ok(ssh) => ssh,
        Err(answer) => return Ok(Err(answer)),
    };
    let routed = domains
        .iter()
        .map(|domain| format!("\\~{domain}"))
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Ok(json!({
        "ssh": ssh, "server": server, "dns_server": server, "public_key": stored.wireguard_public_key,
        "domains": domains, "dns_hook": format!("PostUp = resolvectl dns %i {server}; resolvectl domain %i {routed}"),
        "probe": "gateway.orbit",
    })))
}

fn invalid(code: &'static str, message: &str) -> Answer {
    error(StatusCode::UNPROCESSABLE_ENTITY, code, message, json!({}))
}

fn domains(names: Vec<String>) -> Option<Vec<String>> {
    let mut domains = BTreeSet::new();
    for name in names {
        let domain = name.strip_suffix('.').unwrap_or(&name).to_ascii_lowercase();
        if domain.len() > 253
            || !domain.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && label.as_bytes()[0].is_ascii_alphanumeric()
                    && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        {
            return None;
        }
        domains.insert(domain);
    }
    let covered = |name: &str| {
        name.match_indices('.')
            .any(|(dot, _)| domains.contains(&name[dot + 1..]))
    };
    let minimal = domains
        .iter()
        .filter(|name| !covered(name))
        .cloned()
        .collect::<Vec<_>>();
    (1..=512).contains(&minimal.len()).then_some(minimal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_suffix_set_keeps_only_valid_outer_domains() {
        let names = [
            "gateway.orbit",
            "ORBIT.",
            "deep.example.test",
            "example.test",
            "unrelated.test",
        ];
        assert_eq!(
            domains(names.map(str::to_owned).to_vec()).unwrap(),
            ["example.test", "orbit", "unrelated.test"]
        );
        assert!(domains(vec!["orbit..".into()]).is_none());
        assert!(domains(vec!["orbit".into(), "-bad.example".into()]).is_none());
    }
}
