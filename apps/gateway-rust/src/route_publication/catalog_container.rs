use std::net::Ipv4Addr;

use laravel::db::AnyTransaction;
use serde_json::Value;

use super::caddy::{RouteSite, WebSocketAttachment};
use crate::route_engine::{invalid, valid_domain};

#[derive(laravel::db::FromRow)]
struct StoredContainer {
    node_id: i64,
    domain: String,
    publication: String,
    web_root: Option<String>,
    bridge_address: String,
    t3_port: Option<i64>,
    vite_port: Option<i64>,
    ssr_port: Option<i64>,
    websocket_key: Option<String>,
    websocket_id: Option<String>,
}

pub(super) async fn capture(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
    development: bool,
) -> laravel::Result<Option<RouteSite>> {
    let row = tx.query(
        "select i.node_id,r.domain,r.publication,r.web_root,runtime.bridge_address,
            runtime.t3_port,i.vite_port,i.ssr_port,a.key as websocket_key,a.app_id as websocket_id
         from instances i join instance_runtimes runtime on runtime.instance_id=i.id
         join route_targets t on t.instance_id=i.id join routes r on r.id=t.route_id
         left join websocket_app_targets wa on wa.route_id=r.id left join websocket_apps a on a.id=wa.websocket_app_id
         where i.id=? and r.id=? order by wa.id limit 1",
    ).bind(instance).bind(route).select_one_as::<StoredContainer>().await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let pending = tx.query(
        "select id from operations where id=(select id from operations where kind='instance.migrate'
            and target_type='instance' and target_id=? order by id desc limit 1)
            and status<>'succeeded' and coalesce(json_extract(result,'$.moved'),0)<>1",
    ).bind(instance).scalar::<i64>().await?;
    if pending.is_some() {
        return Err(invalid("caddy.route_catalog_unavailable"));
    }
    let bridge = row
        .bridge_address
        .parse::<Ipv4Addr>()
        .map_err(|_| invalid("caddy.input_invalid"))?;
    if !valid_domain(&row.domain) {
        return Err(invalid("caddy.input_invalid"));
    }
    let processes = tx
        .query(
            "select runtime_config from processes where owner_type='instance' and owner_id=?
         and status<>'removing' order by id",
        )
        .bind(instance)
        .select_as::<Process>()
        .await?;
    let processes = processes
        .iter()
        .map(|row| serde_json::from_str(&row.runtime_config))
        .collect::<Result<Vec<Value>, _>>()
        .map_err(|_| invalid("caddy.route_catalog_unavailable"))?;
    let scope = format!("app-instance-{instance}");
    let vite = vite_port(&processes, row.vite_port, row.ssr_port)?;
    Ok(Some(RouteSite {
        node_id: row.node_id,
        domain: row.domain,
        certificate_scope: row.web_root.map(|_| format!("route-{route}")),
        local_http_upstream: Some(format!("{bridge}:8080")),
        dev_upstream: (row.publication != "public" && row.t3_port.is_some()).then_some(bridge),
        vite_upstream: vite.map(|port| format!("{bridge}:{port}")),
        asleep_marker: development.then(|| format!("/data/caddy/orbit/hibernation/{scope}.asleep")),
        websocket: row
            .websocket_key
            .zip(row.websocket_id)
            .map(|(key, app_id)| WebSocketAttachment { key, app_id }),
        scope,
        ..RouteSite::default()
    }))
}

#[derive(laravel::db::FromRow)]
struct Process {
    runtime_config: String,
}

fn vite_port(
    processes: &[Value],
    allocated: Option<i64>,
    ssr: Option<i64>,
) -> laravel::Result<Option<i64>> {
    let mut presets = processes
        .iter()
        .enumerate()
        .filter(|(_, row)| matches!(row["preset"].as_str(), Some("vite" | "vp-dev")));
    let Some((index, config)) = presets.next() else {
        return Ok(None);
    };
    let assigned = config["preset"] == "vp-dev";
    let unavailable = || invalid("caddy.route_catalog_unavailable");
    let port = if assigned { allocated } else { Some(5173) }.ok_or_else(unavailable)?;
    if presets.next().is_some()
        || !(1024..=65535).contains(&port)
        || [Some(8080), Some(3773), ssr].contains(&Some(port))
    {
        return Err(unavailable());
    }
    let port_text = port.to_string();
    let argument = format!("--port={port}");
    for (other, config) in processes.iter().enumerate() {
        if other == index {
            continue;
        }
        let environment = &config["environment"];
        let args: Vec<_> = config["command"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if environment["PORT"] == port_text
            || environment["ORBIT_DEV_SERVER_PORT"] == port_text
            || args.contains(&argument.as_str())
            || args.windows(2).any(|args| args == ["--port", &port_text])
        {
            return Err(unavailable());
        }
    }
    Ok(assigned.then_some(port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_valid_vp_dev_preset_adds_the_vite_proxy() -> laravel::Result<()> {
        assert_eq!(
            vite_port(&[json!({"preset":"vp-dev"})], Some(5174), None)?,
            Some(5174)
        );
        assert_eq!(vite_port(&[json!({"preset":"vite"})], None, None)?, None);
        assert!(vite_port(&[json!({"preset":"vp-dev"})], Some(8080), None).is_err());
        assert!(
            vite_port(
                &[
                    json!({"preset":"vp-dev"}),
                    json!({"command":["npm","--port","5174"]}),
                ],
                Some(5174),
                None
            )
            .is_err()
        );
        Ok(())
    }
}
