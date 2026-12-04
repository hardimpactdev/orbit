use std::path::Path;

use laravel::db::AnyTransaction;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Manifest {
    principal: String,
    vaults: Vec<Vault>,
    workflows: Vec<Workflow>,
}

#[derive(Deserialize)]
struct Vault {
    vault: String,
    actions: Vec<String>,
    key_pattern: String,
}

#[derive(Deserialize)]
struct Workflow {
    workflow: String,
    actions: Vec<String>,
}

#[derive(Serialize)]
struct Grants<'a> {
    grants: Vec<Grant<'a>>,
}

#[derive(Serialize)]
struct Grant<'a> {
    subject: &'a str,
    effect: &'static str,
    actions: Vec<String>,
    resource: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    condition: Option<String>,
}

pub(super) async fn capture(root: &Path) -> laravel::Result<Value> {
    let path = root.join("swamp/config");
    let manifest: Manifest =
        serde_json::from_slice(&tokio::fs::read(path.join("gateway-workflow-grants.json")).await?)?;
    let serve: Value =
        serde_json::from_slice(&tokio::fs::read(path.join("serve-grants.json")).await?)?;
    let grants = manifest
        .vaults
        .into_iter()
        .map(|vault| Grant {
            subject: &manifest.principal,
            effect: "allow",
            actions: vault.actions,
            resource: format!("vault:{}", vault.vault),
            condition: Some(format!(
                "key.matches({})",
                crate::php_json::encode(&json!(vault.key_pattern))
            )),
        })
        .chain(manifest.workflows.into_iter().map(|workflow| Grant {
            subject: &manifest.principal,
            effect: "allow",
            actions: workflow.actions,
            resource: format!("workflow:{}", workflow.workflow),
            condition: None,
        }))
        .collect();
    Ok(json!({
        "grants/orbit-gateway.yaml": crate::php_json::encode_ordered(&Grants { grants })?,
        "grants/orbit-serve.yaml": crate::php_json::encode(&serve),
    }))
}

pub(super) async fn horizon(
    tx: &mut AnyTransaction<'_>,
    gateway: i64,
    containers: bool,
) -> laravel::Result<String> {
    let process = tx
        .query(
            "select id, name from processes where owner_type = 'App\\Models\\Node' and owner_id = ?
        and json_extract(runtime_config, '$.command[1]') = 'artisan'
        and json_extract(runtime_config, '$.command[2]') = 'horizon' order by id limit 1",
        )
        .bind(gateway)
        .select_one_as::<(i64, String)>()
        .await?;
    Ok(match process {
        Some((id, name)) => format!("orbit-process-{id}-{name}.service"),
        None if containers
            && std::env::var("ORBIT_GATEWAY_HORIZON_CONFIGURED").as_deref() == Ok("1") =>
        {
            "orbit-gateway-horizon.service".into()
        }
        None => String::new(),
    })
}
