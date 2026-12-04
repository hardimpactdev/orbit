//! A development container serves HTTP on its bridge. During a checkout migration,
//! the reserved runtime starts serving only after the move reaches cutover.
use std::net::Ipv4Addr;

use laravel::db::AnyTransaction;
use serde_json::Value;

use super::caddy::RouteSite;
use crate::route_engine::{invalid, valid_domain};

#[derive(laravel::db::FromRow)]
struct Container {
    node_id: i64,
    domain: String,
    web_root: Option<String>,
    publication: String,
    bridge_address: String,
    t3_port: Option<i64>,
    vite_port: Option<i64>,
    ssr_port: Option<i64>,
}

pub(super) async fn placed(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
    development: bool,
) -> laravel::Result<Option<RouteSite>> {
    let container = tx.query(
        "select i.node_id,r.domain,r.web_root,r.publication,rt.bridge_address,rt.t3_port,i.vite_port,i.ssr_port
         from route_targets t join routes r on r.id=t.route_id join instances i on i.id=t.instance_id
         join instance_runtimes rt on rt.instance_id=i.id
         where r.id=? and i.id=? and not coalesce((
             select status!='succeeded' and coalesce(json_type(result,'$.moved'),'null')!='true'
             from operations where kind='instance.migrate' and target_type='instance' and target_id=i.id
             order by id desc limit 1),0)",
    ).bind(route).bind(instance).select_one_as::<Container>().await?;
    let Some(container) = container else {
        return Ok(None);
    };
    if !valid_domain(&container.domain) {
        return Err(invalid("caddy.input_invalid"));
    }
    let bridge: Ipv4Addr = container
        .bridge_address
        .parse()
        .map_err(|_| invalid("caddy.input_invalid"))?;
    let scope = format!("app-instance-{instance}");
    let vite_port = vite_port(tx, instance, &container).await?;
    Ok(Some(RouteSite {
        node_id: container.node_id,
        domain: container.domain,
        certificate_scope: container.web_root.map(|_| format!("route-{route}")),
        local_http_upstream: Some(format!("{bridge}:8080")),
        dev_upstream: (container.t3_port.is_some() && container.publication != "public")
            .then_some(bridge),
        vite_upstream: vite_port.map(|port| format!("{bridge}:{port}")),
        asleep_marker: development.then(|| format!("/data/caddy/orbit/hibernation/{scope}.asleep")),
        scope,
        ..RouteSite::default()
    }))
}

// ContainerProcesses::devServer validates the single preset and its port. Only
// vp-dev uses the assigned port on the ordinary site; vite uses the dev listener.
async fn vite_port(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    container: &Container,
) -> laravel::Result<Option<i64>> {
    #[derive(laravel::db::FromRow)]
    struct Process {
        runtime_config: String,
    }
    let rows = tx.query("select runtime_config from processes where owner_type='instance' and owner_id=? and status!='removing' order by id")
        .bind(instance).select_as::<Process>().await?;
    let configs: Vec<Value> = rows
        .iter()
        .map(|row| serde_json::from_str(&row.runtime_config))
        .collect::<Result<_, _>>()
        .map_err(|_| invalid("caddy.input_invalid"))?;
    checked_vite_port(&configs, container.vite_port, container.ssr_port)
}

fn checked_vite_port(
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
            checked_vite_port(&[json!({"preset":"vp-dev"})], Some(5174), None)?,
            Some(5174)
        );
        assert_eq!(
            checked_vite_port(&[json!({"preset":"vite"})], None, None)?,
            None
        );
        assert!(checked_vite_port(&[json!({"preset":"vp-dev"})], Some(8080), None).is_err());
        assert!(
            checked_vite_port(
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_valid_vp_dev_preset_adds_the_vite_proxy() -> laravel::Result<()> {
        assert_eq!(
            configured_vite_port(&[json!({"preset":"vp-dev"})], Some(5174), None)?,
            Some(5174)
        );
        assert_eq!(
            configured_vite_port(&[json!({"preset":"vite"})], None, None)?,
            None
        );
        assert!(configured_vite_port(&[json!({"preset":"vp-dev"})], Some(8080), None).is_err());
        assert!(
            configured_vite_port(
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
