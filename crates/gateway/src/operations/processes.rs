//! Process Operations: `process.create`, `process.start`, `process.stop`, `process.restart` and
//! `process.destroy`, and `process.install_instance_definitions`, which `instance.create` runs as
//! one of its phases. Each sends the agent one whole action and records its outcome on the
//! Process. An Instance's Process carries its `instance_id`, so the agent acts in that
//! Instance's container.

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Map, Value, json};

use super::{JobResult, db_err, require_online, send_action};
use crate::{
    AppState,
    db::{
        self,
        processes::{self as pdb, NewProcess, Owner, Process},
        projects::ProjectProcess,
    },
};

/// The Process spec members the agent's `process.create` takes.
pub const SPEC_KEYS: &[&str] = &[
    "command",
    "working_directory",
    "environment",
    "restart_policy",
    "required_mount_paths",
    "user",
    "environment_file",
];

pub const RUNNING: &str = "running";
pub const STOPPED: &str = "stopped";

async fn load(id: i64) -> Result<Process, String> {
    pdb::get_process(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("process {id} not found"))
}

async fn set_state(
    id: i64,
    status: &str,
    desired: Option<&str>,
    observed: Option<&str>,
) -> Result<(), String> {
    pdb::set_state(id, status, desired, observed, Utc::now())
        .await
        .map_err(db_err)
}

/// The agent's `process.create` params. They hold environment values: never log them.
pub fn create_params(p: &Process, start: bool) -> Value {
    let mut params = Map::new();
    if let Some(i) = p.instance_id {
        params.insert("instance_id".into(), json!(i));
    }
    params.insert("process_id".into(), json!(p.id));
    params.insert("name".into(), json!(p.name));
    params.insert("start".into(), json!(start));
    for key in SPEC_KEYS {
        if let Some(v) = p.spec.get(*key).filter(|v| !v.is_null()) {
            params.insert((*key).into(), v.clone());
        }
    }
    Value::Object(params)
}

/// The agent's params that name the Process's unit: its id and name, and its Instance.
pub fn target(p: &Process) -> Value {
    let mut t = json!({"process_id": p.id, "name": p.name});
    if let Some(i) = p.instance_id {
        t["instance_id"] = json!(i);
    }
    t
}

/// process.create: the agent installs the unit and starts it when `start` is set. The Process
/// becomes `active`, or `failed` (a later process:destroy cleans up what was installed).
pub async fn create(state: AppState, id: i64, start: bool) -> JobResult {
    let p = load(id).await?;
    install(&state, &p, start).await
}

async fn install(state: &AppState, p: &Process, start: bool) -> JobResult {
    let res = match require_online(&p.node).await {
        Ok(()) => {
            send_action(
                state,
                &p.node,
                action::PROCESS_CREATE,
                create_params(p, start),
            )
            .await
        }
        Err(e) => Err(e),
    };
    let desired = if start { RUNNING } else { STOPPED };
    match &res {
        Ok(out) => set_state(p.id, "active", Some(desired), out["state"].as_str()).await?,
        Err(_) => set_state(p.id, "failed", None, None).await?,
    }
    res.map_err(|e| format!("process {}: {e}", p.name))
}

/// process.start, process.stop and process.restart: the agent changes the unit; the desired
/// state follows on success.
pub async fn control(state: AppState, id: i64, kind: &'static str) -> JobResult {
    let p = load(id).await?;
    require_online(&p.node).await?;
    let out = send_action(&state, &p.node, kind, target(&p)).await?;
    let desired = if kind == action::PROCESS_STOP {
        STOPPED
    } else {
        RUNNING
    };
    set_state(id, &p.status, Some(desired), out["state"].as_str()).await?;
    Ok(out)
}

/// process.destroy: the agent removes the unit; then the record goes.
pub async fn destroy(state: AppState, id: i64) -> JobResult {
    let p = load(id).await?;
    require_online(&p.node).await?;
    let out = send_action(&state, &p.node, action::PROCESS_DESTROY, target(&p)).await?;
    pdb::delete_process(id).await.map_err(db_err)?;
    Ok(out)
}

/// Where an Instance's Processes go.
#[derive(Debug, Clone, PartialEq)]
pub struct InstanceTarget {
    pub instance_id: i64,
    pub node: String,
    pub project_id: i64,
    /// `development` or `production`.
    pub environment: String,
    /// The working directory of a Process whose Project process names none: the application
    /// folder in the container.
    pub application: String,
}

/// One Process to install from a Project process.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub project_process_id: String,
    pub name: String,
    pub spec: Map<String, Value>,
}

/// The Project processes an Instance of `environment` gets, as Process specs placed in its
/// container: without a working directory they run in `application` (Orbit's
/// `ContainerProcesses::placed`). Docker Processes are not built yet, so a matching docker
/// Project process refuses the whole install before anything changes.
pub fn plan(
    definitions: &[ProjectProcess],
    environment: &str,
    application: &str,
) -> Result<Vec<Planned>, String> {
    let matching: Vec<&ProjectProcess> = definitions
        .iter()
        .filter(|d| d.environments.iter().any(|e| e == environment))
        .collect();
    let docker: Vec<&str> = matching
        .iter()
        .filter(|d| d.spec.get("runtime").and_then(Value::as_str) != Some("systemd"))
        .map(|d| d.name.as_str())
        .collect();
    if !docker.is_empty() {
        return Err(format!(
            "process.target_unsupported: only systemd Processes can be installed; docker Project processes: {}",
            docker.join(", ")
        ));
    }
    Ok(matching
        .into_iter()
        .map(|d| {
            let mut spec: Map<String, Value> = SPEC_KEYS
                .iter()
                .filter_map(|k| {
                    d.spec
                        .get(*k)
                        .filter(|v| !v.is_null())
                        .map(|v| ((*k).to_owned(), v.clone()))
                })
                .collect();
            spec.entry("working_directory")
                .or_insert_with(|| json!(application));
            Planned {
                project_process_id: d.id.clone(),
                name: d.name.clone(),
                spec,
            }
        })
        .collect())
}

/// process.install_instance_definitions, a phase of `instance.create`: records one Process per
/// matching Project process, then has the agent install them all in the Instance's container,
/// stopped, and remove every other Process unit there (a copy's seed units). `instance.start`
/// starts them. Each installed Process becomes `active` with desired state `stopped` until then;
/// on failure every one is `failed`. A rerun keeps the records it made. Answers the records.
pub async fn install_instance_definitions(
    state: &AppState,
    target: &InstanceTarget,
) -> Result<Vec<Process>, String> {
    let owner = Owner::Instance(target.instance_id);
    let definitions =
        db::projects::list_project_processes(target.project_id, None, usize::MAX >> 1)
            .await
            .map_err(db_err)?;
    let planned = plan(&definitions, &target.environment, &target.application)?;
    let mut records = Vec::new();
    for item in planned {
        let p = match pdb::find_by_name(&owner, &item.name)
            .await
            .map_err(db_err)?
        {
            Some(p) if p.project_process_id.as_deref() == Some(&item.project_process_id) => p,
            Some(_) => {
                return Err(format!(
                    "process.name_taken: the Instance already has a Process named {}",
                    item.name
                ));
            }
            None => pdb::insert_process(
                &NewProcess {
                    node: target.node.clone(),
                    instance_id: Some(target.instance_id),
                    project_process_id: Some(item.project_process_id),
                    name: item.name,
                    runtime: "systemd".into(),
                    spec: item.spec,
                    desired_state: STOPPED.into(),
                },
                Utc::now(),
            )
            .await
            .map_err(db_err)?,
        };
        records.push(p);
    }
    let params = json!({
        "instance_id": target.instance_id,
        "processes": records.iter().map(|p| create_params(p, false)).collect::<Vec<_>>(),
    });
    let res = match require_online(&target.node).await {
        Ok(()) => {
            send_action(
                state,
                &target.node,
                action::PROCESS_INSTALL_INSTANCE_DEFINITIONS,
                params,
            )
            .await
        }
        Err(e) => Err(e),
    };
    match res {
        Ok(out) => {
            for p in &records {
                let observed = out["installed"].as_array().and_then(|all| {
                    all.iter()
                        .find(|i| i["process_id"].as_i64() == Some(p.id))
                        .and_then(|i| i["state"].as_str())
                });
                set_state(p.id, "active", Some(STOPPED), observed).await?;
            }
            Ok(records)
        }
        Err(e) => {
            for p in &records {
                set_state(p.id, "failed", None, None).await?;
            }
            Err(format!("processes: {e}"))
        }
    }
}

/// After `instance.start` started the Instance's Processes: each one's desired state is
/// `running` with the state the agent saw.
pub async fn record_started(started: &Value) -> Result<(), String> {
    for p in started.as_array().into_iter().flatten() {
        if let Some(id) = p["process_id"].as_i64() {
            set_state(id, "active", Some(RUNNING), p["state"].as_str()).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::state;
    use laravel::Application;

    fn definition(name: &str, envs: &[&str], spec: Value) -> ProjectProcess {
        ProjectProcess {
            id: format!("id-{name}"),
            project_id: 1,
            name: name.into(),
            environments: envs.iter().map(|e| (*e).to_owned()).collect(),
            spec: spec.as_object().unwrap().clone(),
        }
    }

    #[test]
    fn plan_takes_matching_systemd_definitions_placed_in_the_container() {
        let defs = [
            definition(
                "queue",
                &["development", "production"],
                json!({"runtime": "systemd", "command": ["php", "artisan", "queue:work"],
                       "environment": {"A": "x"}, "environment_file": "/srv/workspace/.env",
                       "preset": "vite", "restart_on_deploy": true, "user": null}),
            ),
            definition(
                "reverb",
                &["development"],
                json!({"runtime": "systemd", "command": ["php"], "working_directory": "/srv/workspace/x"}),
            ),
            definition(
                "prod-only",
                &["production"],
                json!({"runtime": "docker", "image": "r", "command": ["x"]}),
            ),
        ];
        let planned = plan(&defs, "development", "/srv/workspace").unwrap();
        assert_eq!(planned.len(), 2);
        assert_eq!(planned[0].name, "queue");
        assert_eq!(planned[0].project_process_id, "id-queue");
        assert_eq!(
            Value::Object(planned[0].spec.clone()),
            json!({"command": ["php", "artisan", "queue:work"], "environment": {"A": "x"},
                   "environment_file": "/srv/workspace/.env", "working_directory": "/srv/workspace"})
        );
        assert_eq!(
            planned[1].spec["working_directory"],
            json!("/srv/workspace/x")
        );
        let err = plan(&defs, "production", "/srv/workspace").unwrap_err();
        assert!(err.starts_with("process.target_unsupported"), "{err}");
        assert!(err.contains("prod-only"));
    }

    fn process(instance_id: Option<i64>) -> Process {
        Process {
            id: 3,
            node: "n".into(),
            instance_id,
            project_process_id: None,
            name: "web".into(),
            runtime: "systemd".into(),
            spec: json!({"command": ["/bin/true"], "user": null, "keep_alive": true})
                .as_object()
                .unwrap()
                .clone(),
            desired_state: RUNNING.into(),
            status: "creating".into(),
            runtime_status: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn params_carry_only_unit_members_and_the_instance() {
        assert_eq!(
            create_params(&process(None), true),
            json!({"process_id": 3, "name": "web", "start": true, "command": ["/bin/true"]})
        );
        assert_eq!(
            target(&process(None)),
            json!({"process_id": 3, "name": "web"})
        );
        // An Instance's Process names its Instance, so the agent acts in its container.
        assert_eq!(
            create_params(&process(Some(9)), false),
            json!({"instance_id": 9, "process_id": 3, "name": "web", "start": false,
                   "command": ["/bin/true"]})
        );
        assert_eq!(
            target(&process(Some(9))),
            json!({"instance_id": 9, "process_id": 3, "name": "web"})
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn install_records_the_processes_and_fails_them_on_an_offline_node(app: Application) {
        let s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        crate::db::sql(
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
             INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (9, 1, 'n1', 'default', 'active', 't', 't');",
        )
        .unwrap()
        .unprepared()
        .await
        .unwrap();
        db::projects::save_project_process(
            &definition(
                "web",
                &["development"],
                json!({"runtime": "systemd", "command": ["/bin/true"]}),
            ),
            Utc::now(),
        )
        .await
        .unwrap();
        let target = InstanceTarget {
            instance_id: 9,
            node: "n1".into(),
            project_id: 1,
            environment: "development".into(),
            application: "/srv/workspace".into(),
        };
        let err = install_instance_definitions(&s, &target).await.unwrap_err();
        assert!(err.contains("offline"), "{err}");
        // A rerun keeps the record the first run made.
        install_instance_definitions(&s, &target).await.unwrap_err();
        let all = pdb::list_processes(&Owner::Instance(9), None, 10)
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        let p = &all[0];
        assert_eq!(p.status, "failed");
        assert_eq!(p.instance_id, Some(9));
        assert_eq!(p.desired_state, STOPPED);
        assert_eq!(p.project_process_id.as_deref(), Some("id-web"));
        assert_eq!(p.spec["working_directory"], json!("/srv/workspace"));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn started_processes_become_running(app: Application) {
        let _s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        let id = pdb::insert_process(
            &NewProcess {
                node: "n1".into(),
                instance_id: None,
                project_process_id: None,
                name: "web".into(),
                runtime: "systemd".into(),
                spec: Map::new(),
                desired_state: STOPPED.into(),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .id;
        record_started(&json!([{"process_id": id, "unit": "u", "state": "active"}]))
            .await
            .unwrap();
        let p = pdb::get_process(id).await.unwrap().unwrap();
        assert_eq!(
            (
                p.status.as_str(),
                p.desired_state.as_str(),
                p.runtime_status.as_deref()
            ),
            ("active", RUNNING, Some("active"))
        );
    }
}
