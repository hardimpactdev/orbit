use anyhow::{Result, ensure};
use reqwest::Method;
use serde_json::json;

use crate::{DEV, DEV_IP, Fleet, PROD, PROD_IP, container, field, guest, number, pass, production};

const IMAGE: &str = "docker.io/library/nginx@sha256:a8b39bd9cf0f83869a2162827a0caf6137ddf759d50a171451b335cecc87d236";
const SERVICE: &str = "10.232.2.23";
const PORT: u16 = 18086;
const WELCOME: &str = "Welcome to nginx!";

async fn schedules(fleet: &Fleet) -> Result<()> {
    let marker = format!("/tmp/{}-schedule", fleet.name);
    let created = fleet
        .succeeded(
            Method::POST,
            "schedules",
            json!({
                "target_type": "node", "node": DEV, "name": fleet.name, "calendar": "daily",
                "command": format!("printf slice6-schedule > {marker}"), "start": false,
            }),
        )
        .await?;
    let id = field(&created.input, "/schedule_id")?;
    let schedule = format!("schedules/{id}");
    let shown = fleet.get(&schedule).await?;
    ensure!(
        shown["target_type"] == "node"
            && shown["node"] == DEV
            && shown["desired_timer_state"] == "disabled",
        "Node Schedule did not install disabled"
    );
    let run = fleet
        .succeeded(Method::POST, &format!("{schedule}/run"), json!({}))
        .await?;
    ensure!(
        guest(DEV, &["cat", &marker]).await? == "slice6-schedule",
        "Node Schedule did not run its command on app-dev"
    );
    for (action, state) in [("enable", "enabled"), ("disable", "disabled")] {
        fleet
            .succeeded(Method::POST, &format!("{schedule}/{action}"), json!({}))
            .await?;
        ensure!(
            fleet.get(&schedule).await?["desired_timer_state"] == state,
            "Node Schedule did not become {state}"
        );
    }
    fleet
        .succeeded(Method::DELETE, &schedule, json!({}))
        .await?;
    fleet.expect(Method::GET, &schedule, None, 404).await?;
    guest(DEV, &["rm", &marker]).await?;
    pass(
        "schedule:node",
        format_args!(
            "schedule={id} create={} run={} create/run/enable/disable/destroy succeeded",
            created.id, run.id
        ),
    );
    Ok(())
}

pub(crate) async fn run(fleet: &Fleet) -> Result<()> {
    schedules(fleet).await?;
    for (node, lan, wireguard) in [(DEV, "10.232.2.22", DEV_IP), (PROD, SERVICE, PROD_IP)] {
        guest(
            node,
            &[
                "ip",
                "address",
                "replace",
                &format!("{lan}/24"),
                "dev",
                "eth0",
            ],
        )
        .await?;
        let path = format!("nodes/{node}");
        fleet
            .write(Method::PATCH, &path, json!({"lan_ip": lan}), 200)
            .await?;
        let shown = fleet.get(&path).await?;
        ensure!(
            shown["lan_ip"] == lan && shown["wireguard_ip"] == wireguard.to_string(),
            "Node {node} did not retain distinct LAN and WireGuard addresses"
        );
        pass(
            "node:lan_ip",
            format_args!("node={node} lan={lan} wireguard={wireguard}"),
        );
    }

    if !fleet.role_active(PROD, "database").await? {
        fleet
            .succeeded(
                Method::POST,
                "nodes/app-prod/roles",
                json!({"role":"database"}),
            )
            .await?;
    }
    let operation = fleet
        .succeeded(
            Method::POST,
            "processes",
            json!({
                "target_type":"node", "target_id":PROD, "name":fleet.name, "runtime":"docker",
                "image":IMAGE, "ports":[format!("{SERVICE}:{PORT}:80")],
                "start":true,
            }),
        )
        .await?;
    let id = number(&operation.input, "/process")?;
    // The operator owns the serving Node's firewall. Open only the consumer
    // Node's source address, then test the Instance ACL on the other side.
    let firewall = "nodes/app-prod/firewall-rules";
    let allowed = fleet
        .succeeded(
            Method::POST,
            firewall,
            json!({
                "action": "allow", "port": PORT.to_string(), "protocol": "tcp",
                "source": format!("{DEV_IP}/32"), "label": fleet.name,
            }),
        )
        .await?;
    let rule = number(&allowed.input, "/rule_id")?;
    let instance = production::candidate(fleet).await?;
    let instance_id = number(&instance, "/id")?;
    let name = field(&instance, "/container")?;
    let path = format!("instances/{instance_id}/node-service-targets");
    let body = json!({"process_id": id, "host_env_key": "PROOF_SERVICE_HOST", "port_env_key": "PROOF_SERVICE_PORT"});
    let url = format!("http://{SERVICE}:{PORT}/");
    let probe = [
        "curl",
        "--noproxy",
        "*",
        "-fsS",
        "--max-time",
        "3",
        url.as_str(),
    ];
    ensure!(
        guest(PROD, &probe).await?.contains(WELCOME),
        "fixture Docker Process did not publish its LAN listener"
    );
    ensure!(
        guest(DEV, &probe).await?.contains(WELCOME),
        "Node firewall did not admit its authorized peer"
    );
    ensure!(
        container(DEV, "orbit-instances", name, &probe)
            .await
            .is_err(),
        "Instance reached LAN service before attachment"
    );
    let attached = fleet.write(Method::POST, &path, body.clone(), 200).await?;
    let target = number(&attached, "/id")?;
    ensure!(
        attached["address"] == SERVICE && attached["port"] == PORT && attached["changed"] == true,
        "attachment did not select the LAN endpoint"
    );
    let listed = fleet.get(&path).await?;
    ensure!(
        listed[0]["id"] == target && listed[0]["address"] == SERVICE,
        "attachment did not list its LAN endpoint"
    );
    let repeated = fleet.write(Method::POST, &path, body, 200).await?;
    ensure!(
        repeated["changed"] == false && repeated["id"] == target,
        "repeat attach changed the target"
    );
    ensure!(
        container(DEV, "orbit-instances", name, &probe)
            .await?
            .contains(WELCOME),
        "attached Instance could not reach its Node service"
    );
    let blocked = fleet
        .expect(Method::POST, &format!("processes/{id}/stop"), None, 409)
        .await?;
    ensure!(
        blocked["error"]["code"] == "process.node_service_endpoint_in_use",
        "attached Process stop was not refused"
    );
    pass(
        "instance:node-service:attach-list",
        format_args!(
            "instance={instance_id} process={id} target={target} endpoint={SERVICE}:{PORT} tcp=reachable stop=409"
        ),
    );
    let detached = fleet
        .succeeded(Method::DELETE, &format!("{path}/{target}"), json!({}))
        .await?;
    ensure!(
        fleet.get(&path).await? == json!([]),
        "detached service still listed"
    );
    ensure!(
        container(DEV, "orbit-instances", name, &probe)
            .await
            .is_err(),
        "detached service stayed reachable"
    );
    ensure!(
        guest(DEV, &probe).await?.contains(WELCOME),
        "serving Node stopped answering during detach"
    );
    pass(
        "instance:node-service:detach",
        format_args!("op={} targets=0 tcp=blocked", detached.id),
    );
    fleet
        .succeeded(Method::DELETE, &format!("processes/{id}"), json!({}))
        .await?;
    fleet
        .succeeded(Method::DELETE, &format!("{firewall}/{rule}"), json!({}))
        .await?;
    Ok(())
}
