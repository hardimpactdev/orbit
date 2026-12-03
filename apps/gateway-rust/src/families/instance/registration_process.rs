//! Capture Project Process definitions for an Instance registration.

use std::{collections::BTreeMap, net::Ipv4Addr};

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
    instance_bridge: Option<String>,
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
    image: Option<String>,
    #[serde(default)]
    ports: Vec<String>,
    #[serde(default)]
    volumes: Vec<Volume>,
    working_directory: Option<String>,
    preset: Option<String>,
    restart_policy: Option<String>,
    #[serde(default)]
    environment: Value,
    #[serde(default)]
    keep_alive: bool,
    restart_on_deploy: Option<bool>,
}

#[derive(Deserialize)]
struct Volume {
    source: String,
    target: String,
    #[serde(default)]
    read_only: Value,
}

#[derive(laravel::db::FromRow)]
pub(super) struct Member {
    pub(super) id: i64,
    pub(super) name: String,
    owner_id: i64,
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

/// Instantiate host development definitions under the parent admission writer.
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
         i.runtime_definitions_captured_at as captured_at, n.instance_bridge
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
                let (directory, config) = spec.for_host(
                    &layout.directory,
                    &layout.environment_file,
                    checkout.instance_bridge.as_deref(),
                )?;
                let directory = directory.map(str::to_owned);
                Ok((definition, spec, directory, config))
            })
            .collect::<laravel::Result<Vec<_>>>()?;
        for (definition, spec, directory, config) in specs {
            let at = engine::now();
            let id = tx.query("insert into processes(owner_type,owner_id,source_definition_id,name,runtime,
                    working_directory,runtime_config,restart_policy,desired_state,status,keep_alive,restart_on_deploy,created_at,updated_at)
                select 'instance', ?, ?, ?, ?, ?, ?, ?, 'running', 'provisioning', ?, ?, ?, ?
                where not exists(select 1 from processes where owner_type in ('instance', 'App\\Models\\Instance')
                    and owner_id=? and name=?) returning id")
                .bind(instance).bind(&definition.id).bind(&definition.name)
                .bind(&spec.runtime).bind(directory)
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
    let members = tx.query("select id,name,owner_id,status,runtime,working_directory,runtime_config,restart_policy,
          systemd_activation_hash is not null or systemd_activation_pending as activated, retired_runtime is not null as retired
          from processes where owner_type in ('instance', 'App\\Models\\Instance') and owner_id=?
          and source_definition_id is not null and status<>'removing' order by id limit 4097")
        .bind(instance).select_as::<Member>().await?;
    if members.len() > 4096 {
        return Err(laravel::abort_with(409, "operation.runtime_limit"));
    }
    Ok(members)
}

impl Specification {
    fn for_host<'a>(
        &'a self,
        directory: &'a str,
        environment_file: &str,
        instance_bridge: Option<&str>,
    ) -> laravel::Result<(Option<&'a str>, Value)> {
        let invalid = || engine::fail("process.installation_input_invalid");
        // Host registration follows the stock checkout path. The Vite preset is container-only.
        if self.preset.as_deref() == Some("vite") {
            return Err(laravel::abort_with(
                409,
                "process.container_command_unsupported",
            ));
        }
        let environment = environment(&self.environment)?;
        match self.runtime.as_str() {
            "systemd" => {
                let mut config =
                    json!({"command": self.command, "environment_file": environment_file});
                if !environment.is_empty() {
                    config["environment"] = json!(environment);
                }
                Ok((
                    self.working_directory.as_deref().or(Some(directory)),
                    config,
                ))
            }
            "docker" => {
                let gateway = instance_bridge.and_then(bridge_gateway);
                if self
                    .ports
                    .iter()
                    .any(|port| reserves_bridge_port(port, gateway))
                {
                    return Err(laravel::abort_with(422, "instance.dev_band_reserved"));
                }
                let volumes = self.volumes.iter().map(|volume| {
                    let read_only = match volume.read_only {
                        Value::Bool(read_only) => read_only,
                        Value::Null => false,
                        _ => match (volume.read_only.as_i64(), volume.read_only.as_str()) {
                            (Some(0), _) | (_, Some("0")) => false,
                            (Some(1), _) | (_, Some("1")) => true,
                            _ => return Err(invalid()),
                        },
                    };
                    Ok(json!({"source": volume.source, "target": volume.target, "read_only": read_only}))
                }).collect::<laravel::Result<Vec<_>>>()?;
                let environment = if environment.is_empty() {
                    json!([])
                } else {
                    json!(environment)
                };
                Ok((
                    self.working_directory.as_deref(),
                    json!({
                        "image": self.image, "command": self.command, "environment": environment,
                        "ports": self.ports, "volumes": volumes,
                    }),
                ))
            }
            _ => Err(invalid()),
        }
    }
}

fn bridge_gateway(cidr: &str) -> Option<Ipv4Addr> {
    let (address, prefix) = cidr.split_once('/')?;
    let address = u32::from(address.parse::<Ipv4Addr>().ok()?);
    let prefix = prefix.parse::<u32>().ok()?;
    let shift = 32_u32.checked_sub(prefix)?;
    let network = address & u32::MAX.checked_shl(shift).unwrap_or_default();
    network.checked_add(1).map(Ipv4Addr::from)
}

fn reserves_bridge_port(specification: &str, gateway: Option<Ipv4Addr>) -> bool {
    fn port(value: &str) -> Option<u16> {
        let value = value.trim();
        let value = value.strip_prefix('+').unwrap_or(value);
        if value.starts_with('0') {
            return None;
        }
        value.parse::<u16>().ok().filter(|port| *port > 0)
    }
    let mapping = match specification.split_once('/') {
        Some((mapping, _)) if specification.ends_with("/tcp") => mapping,
        Some(_) => return false,
        None => specification,
    };
    let Some((binding, container)) = mapping.rsplit_once(':') else {
        return false;
    };
    let (address, published) = binding.rsplit_once(':').unwrap_or(("", binding));
    port(container).is_some()
        && port(published).is_some_and(|port| (5173..=5199).contains(&port))
        && (matches!(address, "" | "0.0.0.0")
            || gateway.is_some_and(|gateway| address.parse() == Ok(gateway)))
}

fn environment(value: &Value) -> laravel::Result<BTreeMap<String, String>> {
    if value.is_null() || value.as_array().is_some_and(Vec::is_empty) {
        return Ok(BTreeMap::new());
    }
    serde_json::from_value(value.clone())
        .map_err(|_| engine::fail("process.installation_input_invalid"))
}

impl Member {
    /// Bind an eligible rendered service within the running parent registration.
    /// The caller checks executor capabilities and publishes the start after committing.
    #[allow(
        dead_code,
        reason = "The public registration member dispatch will call this binder"
    )]
    pub(super) async fn bind_signed(
        &self,
        tx: &mut AnyTransaction<'_>,
        instance: i64,
        operation: i64,
        native_run: uuid::Uuid,
        deadline_ms: i64,
        account: &SignedAccount<'_>,
    ) -> laravel::Result<bool> {
        let Some(files) = self.render(instance, account)? else {
            return Ok(false);
        };
        let unit = crate::process_admission::RegistrationUnit {
            process: self.id,
            name: &self.name,
            rendered_unit: &files.content,
            user: account.user,
            group: account.group,
            uid: account.uid,
            home: account.home,
        };
        crate::process_admission::admit_registration_unit(
            tx,
            operation,
            native_run,
            deadline_ms,
            &unit,
        )
        .await?;
        Ok(true)
    }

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
        if self.owner_id != instance
            || self.runtime != "systemd"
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
            || !environment(&config["environment"])?.is_empty()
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

    #[test]
    fn checks_the_host_bridge_band_and_the_container_only_preset() {
        let gateway = bridge_gateway("10.90.10.9/24");
        assert_eq!(gateway, Some(Ipv4Addr::new(10, 90, 10, 1)));
        for mapping in ["5173:80", "0.0.0.0:5199:80/tcp", "10.90.10.1:5180:80"] {
            assert!(reserves_bridge_port(mapping, gateway), "{mapping}");
        }
        for mapping in ["5173:80/udp", "127.0.0.1:5180:80", "5200:80"] {
            assert!(!reserves_bridge_port(mapping, gateway), "{mapping}");
        }
        let mut preset: Specification = serde_json::from_value(json!({
            "runtime":"systemd","command":["vp","dev"],"preset":"vp-dev"
        }))
        .unwrap();
        let (_, runtime) = preset
            .for_host("/checkout", "/checkout/.env", None)
            .unwrap();
        assert_eq!(
            runtime,
            json!({"command":["vp","dev"],"environment_file":"/checkout/.env"})
        );
        preset.preset = Some("vite".into());
        assert!(
            preset
                .for_host("/checkout", "/checkout/.env", None)
                .unwrap_err()
                .to_string()
                .contains("process.container_command_unsupported")
        );
    }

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
                "create table nodes(id integer primary key, user text, instance_bridge text)",
                "create table instance_runtimes(instance_id integer)",
                "create table process_definitions(id text,project_id integer,name text,spec text,environments text)",
                "create table processes(id integer primary key,owner_type text,owner_id integer,source_definition_id text,
                    name text,runtime text,working_directory text,runtime_config text,restart_policy text,desired_state text,
                    status text,keep_alive boolean,restart_on_deploy boolean,created_at text,updated_at text,
                    systemd_activation_hash text,systemd_activation_pending boolean default 0,retired_runtime text)",
                "create table operations (id integer, kind text, status text, node_id integer, target_id integer,
                    lock_key text, state text, input text, cancel_requested_at text)",
                "create table operation_engine_steps (operation_id integer, name text, node_id integer,
                    action text, target text, after text, status text, sends integer, budget_ms integer,
                    resend_ms integer, on_failure integer, optional integer, created_at text, updated_at text)",
                "insert into nodes values(3,'orbit','10.90.10.0/24')",
                "insert into projects values(2,'app/public')",
                "insert into instances values(4,2,3,'/home/orbit/site',null,1,'reserved',null,null)",
                r#"insert into process_definitions values
                    ('worker-definition',2,'worker','{"runtime":"systemd","command":["/usr/bin/php","artisan","queue:work"],"environment":[]}','["development"]'),
                    ('docker-definition',2,'docker','{"runtime":"docker","image":"redis:7","command":[],"ports":["127.0.0.1:5173:6379"],"volumes":[{"source":"/state","target":"/data","read_only":"1"}]}','["development"]'),
                    ('production-only',2,'production','{"runtime":"docker","command":[]}','["production"]')"#,
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let members = capture(&mut tx, 4, 3).await?;
            assert_eq!(members.len(), 2);
            let docker = &members[0];
            assert_eq!(docker.runtime, "docker");
            assert!(docker.working_directory.is_none());
            assert_eq!(serde_json::from_str::<Value>(&docker.runtime_config)?, json!({
                "image":"redis:7","command":[],"environment":[],"ports":["127.0.0.1:5173:6379"],
                "volumes":[{"source":"/state","target":"/data","read_only":true}],
            }));
            let member = &members[1];
            let account = SignedAccount { user: "orbit", uid: 1000, group: "orbit", home: "/home/orbit" };
            let rendered = member.render(4, &account)?.unwrap();
            assert_eq!(rendered.service, format!("orbit-process-{}-worker.service", member.id));
            assert!(rendered.environment.is_none());
            assert!(rendered.content.contains("WorkingDirectory=/home/orbit/site/app\n"));
            assert!(rendered.content.contains("EnvironmentFile=-/home/orbit/site/app/.env\n"));
            assert!(rendered.content.contains("Environment=VITE_DEV_SERVER_CERT=/home/orbit/.orbit/certificates/app-instance-4/current/cert.pem\n"));
            assert!(rendered.content.contains("ExecStart=\"/usr/bin/env\" "));
            let retried = capture(&mut tx, 4, 3).await?;
            assert_eq!(retried.len(), 2);
            assert_eq!(retried[0].id, docker.id);
            assert_eq!(retried[1].id, member.id);
            let run = uuid::Uuid::new_v4();
            tx.query("insert into operations values (9,'instance.register','running',3,4,?,?,?,null)")
                .bind(format!("process:{}", member.id))
                .bind(json!({"swamp_run_id": run}).to_string())
                .bind(json!({"rust_process_member": member.id}).to_string())
                .statement().await?;
            assert!(member.bind_signed(&mut tx, 4, 9, run, engine::now_ms() + 60_000, &account).await?);
            assert_eq!(tx.query("select count(*) from operation_engine_steps where operation_id=9")
                .scalar::<i64>().await?, Some(7));
            assert_eq!(tx.query("select count(*) from operations").scalar::<i64>().await?, Some(1));
            tx.rollback().await?;
            assert_eq!(db.query("select count(*) from processes").scalar::<i64>().await?, Some(0));
            Ok(())
        }).await
    }
}
