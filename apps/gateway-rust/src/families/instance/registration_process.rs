//! Capture Project Process definitions for an Instance registration.

use std::collections::BTreeMap;

use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    engine,
    process_admission::{instance_layout, node},
};

#[derive(laravel::db::FromRow)]
struct Checkout {
    project: i64,
    checkout: String,
    root: Option<String>,
    laravel: bool,
    user: String,
    captured_at: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Definition {
    id: String,
    name: String,
    spec: String,
}

#[derive(Deserialize)]
struct Specification {
    runtime: String,
    command: Vec<String>,
    working_directory: Option<String>,
    preset: Option<String>,
    restart_policy: Option<String>,
    #[serde(default)]
    environment: BTreeMap<String, String>,
    #[serde(default)]
    keep_alive: bool,
    restart_on_deploy: Option<bool>,
}

#[derive(laravel::db::FromRow)]
pub(super) struct Member {
    pub(super) id: i64,
    pub(super) name: String,
    status: String,
    runtime: String,
    working_directory: Option<String>,
    runtime_config: String,
    restart_policy: String,
    activated: bool,
    retired: bool,
}

pub(super) struct SignedAccount<'a> {
    pub(super) user: &'a str,
    pub(super) uid: u32,
    pub(super) group: &'a str,
    pub(super) home: &'a str,
}

/// Instantiate the ordinary development systemd definitions under the parent admission writer.
/// Other runtime and preset types need native member intent before registration can switch.
#[allow(
    dead_code,
    reason = "The public registration transaction will use this capture"
)]
pub(super) async fn capture(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    node: i64,
) -> laravel::Result<Vec<Member>> {
    let invalid = || engine::fail("process.installation_input_invalid");
    let checkout = tx
        .query(
            "select i.project_id as project, i.checkout_path as checkout,
         coalesce(i.root,p.root) as root, i.source_is_laravel as laravel, n.user,
         i.runtime_definitions_captured_at as captured_at
         from instances i join projects p on p.id=i.project_id join nodes n on n.id=i.node_id
         where i.id=? and i.node_id=? and i.status='reserved'
         and not exists(select 1 from instance_runtimes where instance_id=i.id)",
        )
        .bind(instance)
        .bind(node)
        .select_one_as::<Checkout>()
        .await?
        .ok_or_else(invalid)?;
    if checkout.captured_at.is_none() {
        let definitions = tx.query("select id, name, spec from process_definitions d
             where project_id=? and exists(select 1 from json_each(d.environments) where value='development')
             order by name,id limit 4097")
            .bind(checkout.project).select_as::<Definition>().await?;
        if definitions.len() > 4096 {
            return Err(laravel::abort_with(409, "operation.runtime_limit"));
        }
        let layout = instance_layout::project(
            instance,
            instance_layout::Placement::DevelopmentCheckout {
                checkout: &checkout.checkout,
                user: &checkout.user,
                laravel: checkout.laravel,
            },
            checkout.root.as_deref(),
        )?;
        let specs = definitions
            .into_iter()
            .map(|definition| {
                let spec: Specification =
                    serde_json::from_str(&definition.spec).map_err(|_| invalid())?;
                if spec.runtime != "systemd" || spec.preset.is_some() {
                    return Err(laravel::abort_with(409, "process.target_unsupported"));
                }
                Ok((definition, spec))
            })
            .collect::<laravel::Result<Vec<_>>>()?;
        for (definition, spec) in specs {
            let mut config =
                json!({"command": spec.command, "environment_file": layout.environment_file});
            if !spec.environment.is_empty() {
                config["environment"] = json!(spec.environment);
            }
            let at = engine::now();
            let id = tx.query("insert into processes(owner_type,owner_id,source_definition_id,name,runtime,
                    working_directory,runtime_config,restart_policy,desired_state,status,keep_alive,restart_on_deploy,created_at,updated_at)
                select 'instance', ?, ?, ?, 'systemd', ?, ?, ?, 'running', 'provisioning', ?, ?, ?, ?
                where not exists(select 1 from processes where owner_type in ('instance', 'App\\Models\\Instance')
                    and owner_id=? and name=?) returning id")
                .bind(instance).bind(&definition.id).bind(&definition.name)
                .bind(spec.working_directory.as_deref().unwrap_or(&layout.directory))
                .bind(config.to_string()).bind(spec.restart_policy.as_deref().unwrap_or("never"))
                .bind(spec.keep_alive).bind(spec.restart_on_deploy.unwrap_or(true))
                .bind(&at).bind(&at).bind(instance).bind(&definition.name)
                .insert_returning_id().await?;
            if id.is_none() {
                return Err(laravel::abort_with(409, "process.name_taken"));
            }
        }
        tx.query("update instances set runtime_definitions_captured_at=?,updated_at=? where id=?")
            .bind(engine::now())
            .bind(engine::now())
            .bind(instance)
            .statement()
            .await?;
    }
    let members = tx.query("select id,name,status,runtime,working_directory,runtime_config,restart_policy,
          systemd_activation_hash is not null or systemd_activation_pending as activated, retired_runtime is not null as retired
          from processes where owner_type in ('instance', 'App\\Models\\Instance') and owner_id=?
          and source_definition_id is not null and status<>'removing' order by id limit 4097")
        .bind(instance).select_as::<Member>().await?;
    if members.len() > 4096 {
        return Err(laravel::abort_with(409, "operation.runtime_limit"));
    }
    Ok(members)
}

impl Member {
    /// Render the signed member selected by the stock no-domain, on-demand registration path.
    /// The caller checks checkout scope, account evidence, member count and executor capabilities.
    #[allow(
        dead_code,
        reason = "The registration worker will bind the rendered member"
    )]
    pub(super) fn render(
        &self,
        instance: i64,
        account: &SignedAccount<'_>,
    ) -> laravel::Result<Option<node::Files>> {
        let invalid = || engine::fail("process.installation_input_invalid");
        if self.runtime != "systemd"
            || self.status != "provisioning"
            || self.activated
            || self.retired
            || account.uid == 0
            || account.user == "root"
            || account.group.is_empty()
        {
            return Ok(None);
        }
        let config: Value = serde_json::from_str(&self.runtime_config).map_err(|_| invalid())?;
        if !config["preset"].is_null()
            || !config["user"].is_null()
            || !config["environment"]
                .as_object()
                .is_none_or(|values| values.is_empty())
            || !config["required_mount_paths"]
                .as_array()
                .is_none_or(Vec::is_empty)
        {
            return Ok(None);
        }
        let command = serde_json::from_value::<Vec<String>>(config["command"].clone())
            .map_err(|_| invalid())?;
        let directory = self.working_directory.as_deref().ok_or_else(invalid)?;
        let environment = config["environment_file"].as_str().ok_or_else(invalid)?;
        let certificate_dir = format!(
            "{}/.orbit/certificates/app-instance-{instance}/current",
            account.home.trim_end_matches('/')
        );
        let files = node::render_registration(
            &node::Unit {
                id: self.id,
                name: &self.name,
                working_directory: None,
                user: None,
                command: &command,
                environment: &BTreeMap::new(),
                required_mount_paths: &[],
                restart_policy: &self.restart_policy,
                horizon_drain_seconds: 0,
            },
            &node::Placement {
                user: account.user.to_owned(),
                directory: directory.to_owned(),
            },
            environment,
            &certificate_dir,
        )?;
        Ok(Some(files))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_http::gateway_db;

    #[tokio::test]
    async fn captures_development_definitions_and_renders_the_same_member_on_retry()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        application.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table instances(id integer primary key, project_id integer, node_id integer,
                    checkout_path text, root text, source_is_laravel boolean, status text,
                    runtime_definitions_captured_at text, updated_at text)",
                "create table projects(id integer primary key, root text)",
                "create table nodes(id integer primary key, user text)",
                "create table instance_runtimes(instance_id integer)",
                "create table process_definitions(id text,project_id integer,name text,spec text,environments text)",
                "create table processes(id integer primary key,owner_type text,owner_id integer,source_definition_id text,
                    name text,runtime text,working_directory text,runtime_config text,restart_policy text,desired_state text,
                    status text,keep_alive boolean,restart_on_deploy boolean,created_at text,updated_at text,
                    systemd_activation_hash text,systemd_activation_pending boolean default 0,retired_runtime text)",
                "insert into nodes values(3,'orbit')",
                "insert into projects values(2,'app/public')",
                "insert into instances values(4,2,3,'/home/orbit/site',null,1,'reserved',null,null)",
                r#"insert into process_definitions values
                    ('worker-definition',2,'worker','{"runtime":"systemd","command":["/usr/bin/php","artisan","queue:work"]}','["development"]'),
                    ('production-only',2,'production','{"runtime":"docker","command":[]}','["production"]')"#,
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let members = capture(&mut tx, 4, 3).await?;
            assert_eq!(members.len(), 1);
            let member = &members[0];
            let account = SignedAccount { user: "orbit", uid: 1000, group: "orbit", home: "/home/orbit" };
            let rendered = member.render(4, &account)?.unwrap();
            assert_eq!(rendered.service, format!("orbit-process-{}-worker.service", member.id));
            assert!(rendered.environment.is_none());
            assert!(rendered.content.contains("WorkingDirectory=/home/orbit/site/app\n"));
            assert!(rendered.content.contains("EnvironmentFile=-/home/orbit/site/app/.env\n"));
            assert!(rendered.content.contains("Environment=VITE_DEV_SERVER_CERT=/home/orbit/.orbit/certificates/app-instance-4/current/cert.pem\n"));
            assert!(rendered.content.contains("ExecStart=\"/usr/bin/env\" "));
            let retried = capture(&mut tx, 4, 3).await?;
            assert_eq!(retried.len(), 1);
            assert_eq!(retried[0].id, member.id);
            tx.rollback().await?;
            assert_eq!(db.query("select count(*) from processes").scalar::<i64>().await?, Some(0));
            Ok(())
        }).await
    }
}
