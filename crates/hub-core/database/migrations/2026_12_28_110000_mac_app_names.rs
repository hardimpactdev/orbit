use std::collections::BTreeSet;

use laravel::db::Transaction;
use orbit_proto::macos_app_install::ApprovedMacApp;

use crate::release_pipelines::{PipelineKind, ReleasePipeline};

/// The Mac apps recorded as Tools under a former package, each with its present one and its display name.
const APPS: [(&str, &str, &str); 2] = [
    ("commander", "conn", "Conn for Mac"),
    ("station", "conn_server", "Conn Server"),
];

/// For an app's former package `?1`, its present one `?2` and its display name `?3`. A package on an iPhone or iPad is
/// named by its own release pipeline and stays.
const TOOLS: [&str; 5] = [
    // A node that has both rows keeps the present one, with the newer install of the two.
    "UPDATE tools
     SET (desired_version, status, installed_version, previous_version, installed_at, delivery_attempts,
          failed_operation, error_code, available_version, needs_quit, updates_checked_at, updated_at) =
         (SELECT f.desired_version, f.status, f.installed_version, f.previous_version, f.installed_at,
                 f.delivery_attempts, f.failed_operation, f.error_code, f.available_version, f.needs_quit,
                 f.updates_checked_at, f.updated_at
          FROM tools f WHERE f.node = tools.node AND f.manager = 'orbit' AND f.package = ?1)
     WHERE manager = 'orbit' AND package = ?2
       AND EXISTS (SELECT 1 FROM nodes n WHERE n.name = tools.node AND n.platform NOT IN ('ios', 'ipados'))
       AND EXISTS (SELECT 1 FROM tools f
                   WHERE f.node = tools.node AND f.manager = 'orbit' AND f.package = ?1
                     AND f.installed_version IS NOT NULL
                     AND (tools.installed_version IS NULL OR f.installed_at > COALESCE(tools.installed_at, '')))",
    // A pin on either holds, so no update passes it.
    "UPDATE tools SET pinned = 1
     WHERE manager = 'orbit' AND package = ?2
       AND EXISTS (SELECT 1 FROM nodes n WHERE n.name = tools.node AND n.platform NOT IN ('ios', 'ipados'))
       AND EXISTS (SELECT 1 FROM tools f
                   WHERE f.node = tools.node AND f.manager = 'orbit' AND f.package = ?1 AND f.pinned = 1)",
    "DELETE FROM tools
     WHERE manager = 'orbit' AND package = ?1
       AND EXISTS (SELECT 1 FROM nodes n WHERE n.name = tools.node AND n.platform NOT IN ('ios', 'ipados'))
       AND EXISTS (SELECT 1 FROM tools p
                   WHERE p.node = tools.node AND p.manager = 'orbit' AND p.package = ?2)",
    "UPDATE tools SET package = ?2
     WHERE manager = 'orbit' AND package = ?1
       AND EXISTS (SELECT 1 FROM nodes n WHERE n.name = tools.node AND n.platform NOT IN ('ios', 'ipados'))",
    "UPDATE tools SET display_name = ?3
     WHERE manager = 'orbit' AND package = ?2 AND display_name IS NOT ?3
       AND EXISTS (SELECT 1 FROM nodes n WHERE n.name = tools.node AND n.platform NOT IN ('ios', 'ipados'))",
];

/// The signing targets recorded under a former name: the member that names them, that name and the present one.
const TARGETS: [(&str, &str, &str); 3] = [
    ("bundle", "conn_gpui", "conn"),
    ("bundle", "station", "conn_server"),
    ("binary", "darwin_technician", "darwin_agent"),
];

/// For a target's JSON path `?1`, its former name `?2` and its present one `?3`, in an Operation's result and input.
const OPERATIONS: [&str; 2] = [
    "UPDATE operations SET result = json_replace(result, ?1, ?3)
     WHERE kind = 'macos.app_sign' AND json_extract(result, ?1) = ?2
       AND json_extract(params, '$.repository') = 'hardimpactdev/orbit'",
    "UPDATE operations SET params = json_replace(params, ?1, ?3)
     WHERE kind = 'macos.app_sign' AND json_extract(params, ?1) = ?2
       AND json_extract(params, '$.repository') = 'hardimpactdev/orbit'",
];

/// Upgrades the names of built-in targets in every saved release pipeline, whose ids stay. Returns each id a built-in
/// app's Tools were recorded under because its pipeline named no package, with the app.
async fn upgrade_pipelines(
    tx: &mut Transaction<'_>,
) -> laravel::Result<BTreeSet<(String, ApprovedMacApp)>> {
    let mut packages = BTreeSet::new();
    for row in tx
        .query("SELECT id, config_json FROM release_pipelines")
        .select()
        .await?
    {
        let (id, config) = (row.try_get::<String>(0)?, row.try_get::<String>(1)?);
        // The Hub refuses a row it cannot read wherever it lists pipelines, so there is nothing to upgrade.
        let Ok(mut pipeline) = serde_json::from_str::<ReleasePipeline>(&config) else {
            continue;
        };
        let implicit = pipeline.package.is_none();
        if !pipeline.upgrade_former_names().is_empty() {
            let config = serde_json::to_string(&pipeline)
                .map_err(|err| laravel::Error::msg(format!("encode release pipeline: {err}")))?;
            tx.query("UPDATE release_pipelines SET config_json = ?2 WHERE id = ?1")
                .bind(id.as_str())
                .bind(config)
                .statement()
                .await?;
        }
        if implicit
            && pipeline.kind == PipelineKind::MacosApp
            && ApprovedMacApp::from_slug(&id).is_none()
            && let Some(app) = ApprovedMacApp::from_slug(pipeline.effective_package())
        {
            packages.insert((id, app));
        }
    }
    Ok(packages)
}

/// Gives the Tool rows of Orbit's Mac apps their present packages, and the signing Operations of Orbit's own releases the
/// present names of their targets. A release that is already signed is delivered from its Operation, so it has to name
/// its target as the Hub now does. The Operations' idempotency keys and fingerprints stay. Saved release pipelines keep
/// deciding about the same apps.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let mut packages: Vec<(String, &str, &str)> = APPS
        .into_iter()
        .map(|(former, present, name)| (former.to_owned(), present, name))
        .collect();
    for (id, app) in upgrade_pipelines(tx).await? {
        let name = match app {
            ApprovedMacApp::ConnMac => "Conn for Mac",
            ApprovedMacApp::ConnServer => "Conn Server",
            ApprovedMacApp::Orbit => "Orbit",
            ApprovedMacApp::RemoteControl => "Orbit Remote Control",
        };
        if !packages.iter().any(|(former, ..)| *former == id) {
            packages.push((id, app.slug(), name));
        }
    }
    for (former, present, display_name) in packages {
        for statement in TOOLS {
            let mut query = tx.query(statement).bind(former.as_str()).bind(present);
            if statement.contains("?3") {
                query = query.bind(display_name);
            }
            query.statement().await?;
        }
    }
    for (member, former, present) in TARGETS {
        for path in [format!("$.{member}"), format!("$.receipt.{member}")] {
            for statement in OPERATIONS {
                tx.query(statement)
                    .bind(path.as_str())
                    .bind(former)
                    .bind(present)
                    .statement()
                    .await?;
            }
        }
    }
    Ok(())
}
