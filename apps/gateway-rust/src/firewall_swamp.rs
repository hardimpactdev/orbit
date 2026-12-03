//! Admission for the existing PHP start queue when the Node cannot execute a firewall order.
use laravel::axum::http::StatusCode;
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

pub(crate) struct WorkerSshPublicKey(pub String);

#[derive(laravel::db::FromRow)]
struct SshTarget {
    wireguard_ip: Option<String>,
    user: String,
    ssh_host_key_type: Option<String>,
    ssh_host_key: Option<String>,
}

pub async fn plan(
    tx: &mut AnyTransaction<'_>,
    routed: bool,
    node: i64,
    input: &mut Value,
) -> laravel::Result<Result<Option<&'static str>, Answer>> {
    if routed {
        return Ok(Ok(None));
    }
    match ssh_input(tx, node).await? {
        Ok(ssh) => {
            input["firewall"]["ssh"] = ssh;
            Ok(Ok(Some("operation-firewall-direct")))
        }
        Err(answer) => Ok(Err(answer)),
    }
}

pub(crate) async fn ssh_input(
    tx: &mut AnyTransaction<'_>,
    node: i64,
) -> laravel::Result<Result<Value, Answer>> {
    let target = tx
        .query("select wireguard_ip, user, ssh_host_key_type, ssh_host_key from nodes where id = ?")
        .bind(node)
        .select_one_as::<SshTarget>()
        .await?;
    let Some((host, user, key_type, key)) = target
        .and_then(|target| {
            Some((
                target.wireguard_ip?,
                target.user,
                target.ssh_host_key_type?,
                target.ssh_host_key?,
            ))
        })
        .filter(|(host, user, key_type, key)| {
            !host.is_empty() && !user.is_empty() && !key_type.is_empty() && !key.is_empty()
        })
    else {
        return Ok(Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "swamp.ssh_target_unavailable",
            "Official SSH requires the stored target address, user and host key.",
            json!({}),
        )));
    };
    let (control, public_key) = match ssh_identity(tx).await? {
        Ok(identity) => identity,
        Err(answer) => return Ok(Err(answer)),
    };
    Ok(Ok(json!({
        "control_node_id": control,
        "identity_file": "/etc/orbit/swamp-role-worker/ssh-identity",
        "public_key": public_key,
        "target": {"name": "target", "node_id": node, "host": host, "user": user, "port": 22,
            "host_keys": [format!("{key_type} {key}")]}
    })))
}

pub(crate) async fn ssh_identity(
    tx: &mut AnyTransaction<'_>,
) -> laravel::Result<Result<(i64, String), Answer>> {
    let config = laravel::config::config();
    let public_key = config.get::<WorkerSshPublicKey>().map_or("", |key| {
        key.0.trim_matches([' ', '\t', '\n', '\r', '\0', '\x0b'])
    });
    if !valid_identity(public_key) {
        return Ok(Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "swamp.ssh_identity_unavailable",
            "Configure the swamp worker SSH public key before starting native SSH work.",
            json!({}),
        )));
    }
    #[derive(laravel::db::FromRow)]
    struct Control {
        node_id: i64,
    }
    let control = tx.query("select node_id from node_roles where role = 'swamp' and status in ('active', 'provisioning') limit 1")
        .select_one_as::<Control>().await?;
    let Some(control) = control else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "swamp.node_missing",
            "No Node holds the swamp role.",
            json!({}),
        )));
    };
    Ok(Ok((control.node_id, public_key.to_owned())))
}

fn valid_identity(key: &str) -> bool {
    use base64::Engine as _;
    key.strip_prefix("ssh-ed25519 ")
        .and_then(|rest| rest.split(' ').next())
        .filter(|encoded| encoded.len() == 68 && !key.contains(['\n', '\r']))
        .and_then(|encoded| {
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()
        })
        .is_some_and(|bytes| {
            bytes.len() == 51 && bytes.starts_with(b"\0\0\0\x0bssh-ed25519\0\0\0\x20")
        })
}

pub async fn start(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    node: i64,
    workflow: Option<&str>,
) -> laravel::Result<()> {
    let Some(workflow) = workflow else {
        return crate::engine::record_start(tx, id, node).await;
    };
    let state = json!({"swamp_start":{"workflow": workflow, "key":format!("operation:{id}"), "owner":"swamp"}});
    tx.query("update operations set state = ? where id = ?")
        .bind(state.to_string())
        .bind(id)
        .statement()
        .await?;
    enqueue_start(tx, id).await
}

/// Deliver an already recorded native start through the existing Gateway start queue.
pub(crate) async fn enqueue_start(tx: &mut AnyTransaction<'_>, id: i64) -> laravel::Result<()> {
    tx.query("insert into rust_firewall_starts (operation_id) values (?)")
        .bind(id)
        .statement()
        .await?;
    Ok(())
}
