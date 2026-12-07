//! Process Operations: `process.create`, `process.start`, `process.stop`, `process.restart`,
//! `process.destroy` and `process.install_instance_definitions`. Each sends the agent one
//! whole action and records its outcome on the Process.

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
];

pub const RUNNING: &str = "running";
pub const STOPPED: &str = "stopped";

fn load(state: &AppState, id: i64) -> Result<Process, String> {
    pdb::get_process(&state.db.lock().unwrap(), id)
        .map_err(db_err)?
        .ok_or_else(|| format!("process {id} not found"))
}

fn set_state(
    state: &AppState,
    id: i64,
    status: &str,
    desired: Option<&str>,
    observed: Option<&str>,
) -> Result<(), String> {
    pdb::set_state(
        &state.db.lock().unwrap(),
        id,
        status,
        desired,
        observed,
        Utc::now(),
    )
    .map_err(db_err)
}

/// The agent's `process.create` params. They hold environment values: never log them.
pub fn create_params(p: &Process, start: bool) -> Value {
    let mut params = Map::new();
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

fn target(p: &Process) -> Value {
    json!({"process_id": p.id, "name": p.name})
}

/// process.create: the agent installs the unit and starts it when `start` is set. The Process
/// becomes `active`, or `failed` (a later process:destroy cleans up what was installed).
pub async fn create(state: AppState, id: i64, start: bool) -> JobResult {
    let p = load(&state, id)?;
    install(&state, &p, start).await
}

async fn install(state: &AppState, p: &Process, start: bool) -> JobResult {
    let res = match require_online(state, &p.node) {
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
        Ok(out) => set_state(state, p.id, "active", Some(desired), out["state"].as_str())?,
        Err(_) => set_state(state, p.id, "failed", None, None)?,
    }
    res.map_err(|e| format!("process {}: {e}", p.name))
}

/// process.start, process.stop and process.restart: the agent changes the unit; the desired
/// state follows on success.
pub async fn control(state: AppState, id: i64, kind: &'static str) -> JobResult {
    let p = load(&state, id)?;
    require_online(&state, &p.node)?;
    let out = send_action(&state, &p.node, kind, target(&p)).await?;
    let desired = if kind == action::PROCESS_STOP {
        STOPPED
    } else {
        RUNNING
    };
    set_state(&state, id, &p.status, Some(desired), out["state"].as_str())?;
    Ok(out)
}

/// process.destroy: the agent removes the unit; then the record goes.
pub async fn destroy(state: AppState, id: i64) -> JobResult {
    let p = load(&state, id)?;
    require_online(&state, &p.node)?;
    let out = send_action(&state, &p.node, action::PROCESS_DESTROY, target(&p)).await?;
    pdb::delete_process(&state.db.lock().unwrap(), id).map_err(db_err)?;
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
}

/// One Process to install from a Project process.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub project_process_id: String,
    pub name: String,
    pub spec: Map<String, Value>,
}

/// The Project processes an Instance of `environment` gets, as Process specs. Docker
/// Processes are not built yet, so a matching docker Project process refuses the whole
/// install before anything changes.
pub fn plan(definitions: &[ProjectProcess], environment: &str) -> Result<Vec<Planned>, String> {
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
        .map(|d| Planned {
            project_process_id: d.id.clone(),
            name: d.name.clone(),
            spec: SPEC_KEYS
                .iter()
                .filter_map(|k| d.spec.get(*k).map(|v| ((*k).to_owned(), v.clone())))
                .collect(),
        })
        .collect())
}

/// Starts process.install_instance_definitions for a new Instance.
///
/// Check point: `instance.create` does not call this yet. Its `instance.start` phase installs
/// the development Project processes inside the container itself, without Process records.
/// Joining the two needs the agent's `process.*` actions to run inside the container.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "instance.create calls it once process.* runs inside containers"
    )
)]
pub fn start_install_instance_definitions(
    state: &AppState,
    target: InstanceTarget,
) -> rusqlite::Result<db::Operation> {
    let input = json!({
        "instance_id": target.instance_id,
        "project_id": target.project_id,
        "environment": target.environment,
    });
    let node = target.node.clone();
    super::start(
        state,
        &node,
        super::kind::PROCESS_INSTALL_INSTANCE_DEFINITIONS,
        input,
        move |s| install_instance_definitions(s, target),
    )
}

/// process.install_instance_definitions: records one Process per matching Project process and
/// has the agent install and start each, in name order. A rerun installs the Processes an
/// earlier run left again; the agent's create repeats without change.
pub async fn install_instance_definitions(state: AppState, target: InstanceTarget) -> JobResult {
    let planned = {
        let conn = state.db.lock().unwrap();
        let definitions =
            db::projects::list_project_processes(&conn, target.project_id, None, usize::MAX >> 1)
                .map_err(db_err)?;
        plan(&definitions, &target.environment)?
    };
    let owner = Owner::Instance(target.instance_id);
    let mut installed = Vec::new();
    for item in planned {
        let p = {
            let conn = state.db.lock().unwrap();
            match pdb::find_by_name(&conn, &owner, &item.name).map_err(db_err)? {
                Some(p) if p.project_process_id.as_deref() == Some(&item.project_process_id) => p,
                Some(_) => {
                    return Err(format!(
                        "process.name_taken: the Instance already has a Process named {}",
                        item.name
                    ));
                }
                None => pdb::insert_process(
                    &conn,
                    &NewProcess {
                        node: target.node.clone(),
                        instance_id: Some(target.instance_id),
                        project_process_id: Some(item.project_process_id),
                        name: item.name,
                        runtime: "systemd".into(),
                        spec: item.spec,
                        desired_state: RUNNING.into(),
                    },
                    Utc::now(),
                )
                .map_err(db_err)?,
            }
        };
        let out = install(&state, &p, true).await?;
        installed
            .push(json!({"id": p.id, "name": p.name, "unit": out["unit"], "state": out["state"]}));
    }
    Ok(json!({"processes": installed}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::state;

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
    fn plan_takes_matching_systemd_definitions_and_their_unit_members() {
        let defs = [
            definition(
                "queue",
                &["development", "production"],
                json!({"runtime": "systemd", "command": ["php", "artisan", "queue:work"],
                       "environment": {"A": "x"}, "preset": "vite", "restart_on_deploy": true}),
            ),
            definition(
                "prod-only",
                &["production"],
                json!({"runtime": "docker", "image": "r", "command": ["x"]}),
            ),
        ];
        let planned = plan(&defs, "development").unwrap();
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].name, "queue");
        assert_eq!(planned[0].project_process_id, "id-queue");
        assert_eq!(
            Value::Object(planned[0].spec.clone()),
            json!({"command": ["php", "artisan", "queue:work"], "environment": {"A": "x"}})
        );
        let err = plan(&defs, "production").unwrap_err();
        assert!(err.starts_with("process.target_unsupported"), "{err}");
        assert!(err.contains("prod-only"));
    }

    #[test]
    fn create_params_carry_only_unit_members() {
        let p = Process {
            id: 3,
            node: "n".into(),
            instance_id: None,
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
        };
        assert_eq!(
            create_params(&p, true),
            json!({"process_id": 3, "name": "web", "start": true, "command": ["/bin/true"]})
        );
    }

    #[tokio::test]
    async fn install_records_the_processes_and_fails_them_on_an_offline_node() {
        let s = state().await;
        let project_id = {
            let conn = s.db.lock().unwrap();
            db::insert_node(&conn, "n1", "h", &[], Utc::now()).unwrap();
            conn.execute_batch(
                "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
                 VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
                 INSERT INTO instances (id, project_id, node, name, status, environment, created_at, updated_at)
                 VALUES (9, 1, 'n1', 'default', 'active', '{}', 't', 't');",
            )
            .unwrap();
            db::projects::save_project_process(
                &conn,
                &definition(
                    "web",
                    &["development"],
                    json!({"runtime": "systemd", "command": ["/bin/true"]}),
                ),
                Utc::now(),
            )
            .unwrap();
            1
        };
        let target = InstanceTarget {
            instance_id: 9,
            node: "n1".into(),
            project_id,
            environment: "development".into(),
        };
        let op = start_install_instance_definitions(&s, target).unwrap();
        assert_eq!(op.kind, "process.install_instance_definitions");
        let mut finished = None;
        for _ in 0..100 {
            let got = db::get_operation(&s.db.lock().unwrap(), op.id)
                .unwrap()
                .unwrap();
            if got.status != db::Status::Running {
                finished = Some(got);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let finished = finished.expect("operation finished");
        assert!(finished.error.unwrap().contains("offline"));
        let conn = s.db.lock().unwrap();
        let p = pdb::find_by_name(&conn, &Owner::Instance(9), "web")
            .unwrap()
            .unwrap();
        assert_eq!(p.status, "failed");
        assert_eq!(p.project_process_id.as_deref(), Some("id-web"));
    }
}
