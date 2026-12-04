use std::net::Ipv4Addr;

use laravel::db::AnyTransaction;
use serde_json::Value;

use super::caddy::RouteSite;
use crate::route_engine::invalid;

#[derive(laravel::db::FromRow)]
struct StoredProxy {
    domain: String,
    publication: String,
    node_id: Option<i64>,
    wireguard_ip: Option<String>,
    upstream: Option<String>,
    trusted_peer: Option<String>,
}

pub(super) async fn capture(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    node: Option<i64>,
) -> laravel::Result<Option<RouteSite>> {
    let stored = tx.query(
        "select r.domain,r.publication,r.node_id,n.wireguard_ip,p.upstream,
            case when target.status='active' and exists(
                select 1 from node_access access where access.consumer_node_id=r.node_id and access.serving_node_id=target.id
            ) then target.wireguard_ip end as trusted_peer
         from routes r left join nodes n on n.id=r.node_id
         left join route_custom_proxies p on p.route_id=r.id left join nodes target on target.id=p.node_id
         where r.id=?",
    ).bind(route).select_one_as::<StoredProxy>().await?
        .ok_or_else(|| invalid("caddy.route_catalog_unavailable"))?;
    if stored.publication == "public" {
        return public_site(tx, route, node, stored.domain).await;
    }
    let Some(host) = stored
        .node_id
        .filter(|id| node.is_none_or(|node| node == *id))
    else {
        return Ok(None);
    };
    let Some(value) = stored.upstream.filter(|_| {
        stored
            .wireguard_ip
            .as_deref()
            .is_some_and(|wireguard| !wireguard.is_empty())
    }) else {
        return Ok(None);
    };
    let scope = format!("route-{route}");
    let (local_http_upstream, managed_tls_upstream) =
        proxy_upstreams(&value, stored.trusted_peer.as_deref())?;
    Ok(Some(RouteSite {
        node_id: host,
        domain: stored.domain,
        certificate_scope: Some(scope.clone()),
        scope,
        local_http_upstream,
        managed_tls_upstream,
        ..RouteSite::default()
    }))
}

#[derive(laravel::db::FromRow)]
struct PublishedProcess {
    ingress_id: i64,
    ingress_lan: Option<String>,
    service_wireguard: Option<String>,
    service_lan: Option<String>,
    platform: String,
    runtime: String,
    runtime_config: String,
}

async fn public_site(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    node: Option<i64>,
    domain: String,
) -> laravel::Result<Option<RouteSite>> {
    let source = tx.query(
        r"select ingress.id as ingress_id,ingress.lan_ip as ingress_lan, service.wireguard_ip as service_wireguard,
            service.lan_ip as service_lan,service.platform,process.runtime, process.runtime_config
         from routes r join route_custom_proxies proxy on proxy.route_id=r.id
         join processes process on process.id=proxy.process_id and process.owner_type='App\Models\Node'
         join nodes service on service.id=process.owner_id
         join nodes ingress on ingress.id=(select role.node_id from node_roles role where role.cluster_id=r.cluster_id
            and role.role='ingress' and (role.status in ('active','provisioning')
                or (role.status='failed' and role.failed_step like 'converge:%')) order by role.id limit 1)
         where r.id=? and r.node_id is null and r.status in ('active','activating') and ingress.id=coalesce(?,ingress.id)
            and ingress.status='active' and r.replacement_step in ('public-activated','ingress-firewall','cleanup')",
    ).bind(route).bind(node).select_one_as::<PublishedProcess>().await?;
    source
        .map(|source| {
            let config: Value = serde_json::from_str(&source.runtime_config)
                .map_err(|_| invalid("route.upstream_unresolved"))?;
            let upstream = published_listener(&source, &config)?;
            Ok(RouteSite {
                node_id: source.ingress_id,
                domain,
                scope: format!("route-{route}-ingress"),
                public_listener: true,
                local_http_upstream: Some(upstream),
                ..RouteSite::default()
            })
        })
        .transpose()
}

fn published_listener(source: &PublishedProcess, config: &Value) -> laravel::Result<String> {
    let unavailable = || invalid("route.upstream_unresolved");
    let parse = |value: Option<&str>| value.and_then(|value| value.parse::<Ipv4Addr>().ok());
    let lan = parse(source.service_lan.as_deref());
    let ingress = parse(source.ingress_lan.as_deref());
    let same_lan = lan
        .zip(ingress)
        .is_some_and(|(a, b)| a.octets()[..3] == b.octets()[..3]);
    let address = if same_lan {
        lan
    } else {
        parse(source.service_wireguard.as_deref())
    }
    .filter(|_| source.platform == "linux" && source.runtime == "docker")
    .ok_or_else(unavailable)?;
    let address = address.to_string();
    let mut listeners = config["ports"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let spec = value.as_str()?;
            let spec = if let Some((spec, protocol)) = spec.split_once('/') {
                (protocol == "tcp").then_some(spec)?
            } else {
                spec
            };
            let (bound, container) = spec.rsplit_once(':')?;
            container.parse::<u16>().ok().filter(|port| *port > 0)?;
            let (bind, port) = bound.rsplit_once(':')?;
            (bind == address).then_some(())?;
            port.parse::<u16>().ok().filter(|port| *port > 0)
        });
    let port = listeners
        .next()
        .filter(|_| listeners.next().is_none())
        .ok_or_else(unavailable)?;
    Ok(format!("{address}:{port}"))
}

fn proxy_upstreams(
    value: &str,
    trusted_peer: Option<&str>,
) -> laravel::Result<(Option<String>, Option<String>)> {
    let bad = || invalid("route.upstream_invalid");
    let (scheme, address) = value.split_once("://").ok_or_else(bad)?;
    let address = if scheme == "http" {
        address.strip_suffix('/').unwrap_or(address)
    } else {
        address
    };
    let (host, port) = address.rsplit_once(':').ok_or_else(bad)?;
    let port = port
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(bad)?;
    match scheme {
        "http" => {
            let host = match host.to_ascii_lowercase().as_str() {
                "localhost" | "127.0.0.1" => "127.0.0.1",
                "[::1]" => "[::1]",
                _ => return Err(bad()),
            };
            Ok((Some(format!("{host}:{port}")), None))
        }
        "https" if Some(host) == trusted_peer && host.parse::<Ipv4Addr>().is_ok() => {
            Ok((None, Some(format!("{host}:{port}"))))
        }
        _ => Err(bad()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_proxy_uses_the_single_tcp_listener_on_the_selected_network() -> laravel::Result<()> {
        let mut process = PublishedProcess {
            ingress_id: 1,
            ingress_lan: Some("192.0.2.10".to_owned()),
            service_wireguard: Some("10.44.0.5".to_owned()),
            service_lan: Some("192.0.2.5".to_owned()),
            platform: "linux".to_owned(),
            runtime: "docker".to_owned(),
            runtime_config: String::new(),
        };
        let ports = serde_json::json!({"ports":[
            "192.0.2.5:8080:80/tcp",
            "192.0.2.5:8090:90/udp",
            "10.44.0.5:9080:80"
        ]});
        assert_eq!(published_listener(&process, &ports)?, "192.0.2.5:8080");
        process.ingress_lan = Some("192.0.9.9".to_owned());
        assert_eq!(published_listener(&process, &ports)?, "10.44.0.5:9080");
        assert!(
            published_listener(
                &process,
                &serde_json::json!({"ports":[
                    "10.44.0.5:9080:80","10.44.0.5:9090:90"
                ]})
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn stored_proxy_authority_keeps_http_loopback_and_tls_peer_constraints() -> laravel::Result<()>
    {
        assert_eq!(
            proxy_upstreams("http://LOCALHOST:9000/", None)?,
            (Some("127.0.0.1:9000".to_owned()), None)
        );
        assert_eq!(
            proxy_upstreams("https://10.44.0.5:443", Some("10.44.0.5"))?,
            (None, Some("10.44.0.5:443".to_owned()))
        );
        for upstream in [
            "http://10.44.0.5:9000",
            "http://localhost:9000/path",
            "https://10.44.0.6:443",
            "https://10.44.0.5:443/",
        ] {
            assert!(proxy_upstreams(upstream, Some("10.44.0.5")).is_err());
        }
        Ok(())
    }
}
