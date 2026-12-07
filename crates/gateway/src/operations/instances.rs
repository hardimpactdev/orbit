//! The Instance Operations. The Gateway renders every value and sends one action per machine phase, as Orbit's engine
//! sends one order per phase:
//!
//! - `instance.create`: `instance.create` (the container and its checkout), `instance.run_steps` (the Project's setup
//!   steps), `instance.start` (FrankenPHP and the Project processes) and, for the Project's default, `instance.seed`.
//! - `instance.destroy`: `instance.destroy`, then the record goes.
//!
//! A failed Operation leaves the Instance `failed`, to destroy and create again.

use std::time::Instant;

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Map, Value, json};

use super::{JobResult, db_err, require_online, send_action};
use crate::{
    AppState,
    db::{
        Operation,
        instances::{self as idb, Instance, status},
        projects::{self as pdb, Project},
    },
};

pub const CREATE: &str = "instance.create";
pub const DESTROY: &str = "instance.destroy";

/// The workspace inside every Instance container.
pub const WORKSPACE: &str = "/srv/workspace";

/// The development environment a Project process must name to run in an Instance.
pub const DEVELOPMENT: &str = "development";

/// The web root inside the container: the Instance's root, else the Project's.
pub fn web_root(i: &Instance, p: &Project) -> Option<String> {
    i.root
        .as_deref()
        .or(p.root.as_deref())
        .filter(|r| *r != ".")
        .map(|r| format!("{WORKSPACE}/{r}"))
}

/// The application folder: the web root without its last `public` segment, else the workspace (Orbit's
/// `ApplicationDirectory`). It holds `.env` and is where setup steps and FrankenPHP run.
pub fn application(i: &Instance, p: &Project) -> String {
    let root = i.root.as_deref().or(p.root.as_deref()).unwrap_or(".");
    match root.rsplit_once('/') {
        Some((parent, "public")) => format!("{WORKSPACE}/{parent}"),
        None if root == "public" => WORKSPACE.to_owned(),
        _ if root == "." => WORKSPACE.to_owned(),
        _ => format!("{WORKSPACE}/{root}"),
    }
}

/// Whether the Project serves web pages: every repository type but a package.
pub fn serves_web(p: &Project) -> bool {
    !matches!(p.kind.as_str(), "laravel-package" | "node-package")
}

fn load(state: &AppState, id: i64) -> Result<(Instance, Project), String> {
    let conn = state.db.lock().unwrap();
    let i = idb::get(&conn, id)
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {id} was removed"))?;
    let p = project_by_id(&conn, i.project_id)?;
    Ok((i, p))
}

fn project_by_id(conn: &rusqlite::Connection, id: i64) -> Result<Project, String> {
    let slug: String = conn
        .query_row("SELECT slug FROM projects WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .map_err(db_err)?;
    pdb::get_project(conn, &slug)
        .map_err(db_err)?
        .ok_or_else(|| format!("project {id} was removed"))
}

/// The development Project processes as `instance.start` takes them. Environment values are secrets.
pub fn processes(
    conn: &rusqlite::Connection,
    i: &Instance,
    p: &Project,
) -> rusqlite::Result<Vec<Value>> {
    let all = pdb::list_project_processes(conn, p.id, None, 10_000)?;
    Ok(all
        .into_iter()
        .filter(|d| d.environments.iter().any(|e| e == DEVELOPMENT))
        .map(|d| {
            let spec = &d.spec;
            json!({
                "id": d.id,
                "name": d.name,
                "command": spec.get("command").cloned().unwrap_or(json!([])),
                "working_directory": spec.get("working_directory").and_then(Value::as_str)
                    .map_or_else(|| application(i, p), str::to_owned),
                "environment": spec.get("environment").cloned().unwrap_or(json!({})),
                "environment_file": spec.get("environment_file").cloned().unwrap_or(Value::Null),
                "restart_policy": spec.get("restart_policy").cloned().unwrap_or(Value::Null),
            })
        })
        .collect())
}

/// The `.env` lines of the rendered values, quoted as phpdotenv reads them. The values are secrets.
pub fn render_env(values: &Map<String, Value>) -> String {
    // Keys are sorted so the file is the same however the map was built.
    let mut entries: Vec<_> = values.iter().collect();
    entries.sort_by_key(|(k, _)| *k);
    let mut out = String::new();
    for (k, v) in entries {
        let v = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
        if v.contains([' ', '#', '"', '\'', '$', '\\', '\n']) {
            let escaped = v.replace('\\', "\\\\").replace('"', "\\\"");
            out.push_str(&format!("{k}=\"{escaped}\"\n"));
        } else {
            out.push_str(&format!("{k}={v}\n"));
        }
    }
    out
}

/// The names the node merges the render with (Orbit's `cloneKeys`): the Instance owns every key the Gateway renders; a
/// copy's values that name its default's domain move to its own. No attachment exists yet, so nothing is dropped or
/// guarded; instance:database:add adds the default's connection keys here.
pub fn merge_names(i: &Instance, default_domain: Option<String>) -> Value {
    let mut own: Vec<_> = i.environment.keys().collect();
    own.sort();
    json!({
        "own": own,
        "drop": [],
        "guard": [],
        "hosts": {"from": default_domain.into_iter().collect::<Vec<_>>(), "to": i.domain},
    })
}

/// instance.create: makes the container and its checkout, runs the setup steps, starts the Instance, and seeds a
/// default. Every phase's seconds go into the result.
pub async fn create(state: AppState, id: i64) -> JobResult {
    let res = create_phases(&state, id).await;
    let now = Utc::now();
    let conn = state.db.lock().unwrap();
    let next = if res.is_ok() {
        status::ACTIVE
    } else {
        status::FAILED
    };
    idb::set_status(&conn, id, next, now).map_err(db_err)?;
    res
}

async fn create_phases(state: &AppState, id: i64) -> JobResult {
    let started = Instant::now();
    let mut phases = Map::new();
    let (i, p) = load(state, id)?;
    require_online(state, &i.node)?;
    let mut default_domain = None;
    let source = match i.source_instance_id {
        None => Value::Null,
        Some(src) => {
            let d = idb::get(&state.db.lock().unwrap(), src)
                .map_err(db_err)?
                .ok_or("the default Instance was removed")?;
            default_domain.clone_from(&d.domain);
            let snapshot = d
                .seed_snapshot
                .ok_or("instance.default_seed_missing: the default has no seed")?;
            json!({"instance_id": d.id, "snapshot": snapshot})
        }
    };
    let app = application(&i, &p);
    let params = json!({
        "instance_id": i.id,
        "repository_url": p.repository_url,
        "branch": i.branch,
        "source": source,
        "application": app,
        "environment": {"content": render_env(&i.environment), "merge": merge_names(&i, default_domain)},
    });
    let t = Instant::now();
    let made = send_action(state, &i.node, action::INSTANCE_CREATE, params)
        .await
        .map_err(|e| format!("create: {e}"))?;
    phases.insert("create".into(), json!(secs(t)));
    let field = |k: &str| {
        made[k]
            .as_str()
            .map(str::to_owned)
            .ok_or(format!("create: the answer has no {k}"))
    };
    let (container, address, branch, commit) = (
        field("container")?,
        field("address")?,
        field("branch")?,
        field("commit")?,
    );
    idb::set_container(
        &state.db.lock().unwrap(),
        id,
        &container,
        &address,
        &branch,
        &commit,
        Utc::now(),
    )
    .map_err(db_err)?;

    let (steps, processes) = {
        let conn = state.db.lock().unwrap();
        (
            idb::setup_steps(&conn, p.id).map_err(db_err)?,
            processes(&conn, &i, &p).map_err(db_err)?,
        )
    };
    if !steps.is_empty() {
        let t = Instant::now();
        let params =
            json!({"instance_id": i.id, "instance_name": i.name, "directory": app, "steps": steps});
        send_action(state, &i.node, action::INSTANCE_RUN_STEPS, params)
            .await
            .map_err(|e| format!("run_steps: {e}"))?;
        phases.insert("run_steps".into(), json!(secs(t)));
    }

    // Check point: the route family publishes the Instance's Route (`domain`) and instance:database:add attaches its
    // database before the start; both write their keys into `.env`.
    let t = Instant::now();
    let web = (serves_web(&p))
        .then(|| web_root(&i, &p))
        .flatten()
        .map(|root| json!({"root": root, "application": app}));
    let started_units = send_action(
        state,
        &i.node,
        action::INSTANCE_START,
        json!({"instance_id": i.id, "web": web, "processes": processes}),
    )
    .await
    .map_err(|e| format!("start: {e}"))?;
    phases.insert("start".into(), json!(secs(t)));

    let mut seed = Value::Null;
    if i.is_default() {
        let t = Instant::now();
        let snapshot = format!("seed-{commit}");
        send_action(
            state,
            &i.node,
            action::INSTANCE_SEED,
            json!({"instance_id": i.id, "snapshot": snapshot}),
        )
        .await
        .map_err(|e| format!("seed: {e}"))?;
        idb::set_seed(
            &state.db.lock().unwrap(),
            id,
            &snapshot,
            &commit,
            Utc::now(),
        )
        .map_err(db_err)?;
        phases.insert("seed".into(), json!(secs(t)));
        seed = json!(snapshot);
    }
    Ok(json!({
        "instance_id": i.id,
        "container": container,
        "address": address,
        "branch": branch,
        "commit": commit,
        "from": made["from"],
        "seed": seed,
        "units": started_units["units"],
        "phases": phases,
        "node_seconds": made["seconds"],
        "seconds": secs(started),
    }))
}

/// instance.destroy: the node deletes the container and the mirror, then the record goes. On failure the Instance is
/// `failed`.
pub async fn destroy(state: AppState, id: i64) -> JobResult {
    let res = async {
        let (i, _) = load(&state, id)?;
        require_online(&state, &i.node)?;
        // Check point: the route family withdraws the Instance's Routes and instance:database:remove detaches its
        // database here, before the container goes.
        send_action(
            &state,
            &i.node,
            action::INSTANCE_DESTROY,
            json!({"instance_id": i.id}),
        )
        .await
    }
    .await;
    let conn = state.db.lock().unwrap();
    match res {
        Ok(out) => {
            idb::delete(&conn, id).map_err(db_err)?;
            Ok(out)
        }
        Err(e) => {
            idb::set_status(&conn, id, status::FAILED, Utc::now()).map_err(db_err)?;
            Err(e)
        }
    }
}

/// After a Gateway restart fails an interrupted Instance Operation, its Instance is `failed`.
pub fn interrupted(conn: &rusqlite::Connection, op: &Operation) -> rusqlite::Result<()> {
    if (op.kind == CREATE || op.kind == DESTROY)
        && let Some(id) = op.input["instance_id"].as_i64()
    {
        idb::set_status(conn, id, status::FAILED, Utc::now())?;
    }
    Ok(())
}

fn secs(t: Instant) -> f64 {
    (t.elapsed().as_secs_f64() * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn project(root: Option<&str>, kind: &str) -> Project {
        Project {
            id: 1,
            name: "shop".into(),
            slug: "shop".into(),
            code: "SHO".into(),
            kind: kind.into(),
            repository_url: Some("https://github.com/a/shop".into()),
            repository_identity: None,
            source_access: "github_app".into(),
            default_branch: Some("main".into()),
            root: root.map(str::to_owned),
            node: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn instance(root: Option<&str>) -> Instance {
        Instance {
            id: 3,
            project_id: 1,
            node: "n".into(),
            name: "default".into(),
            branch: None,
            root: root.map(str::to_owned),
            domain: None,
            status: status::CREATING.into(),
            container: None,
            address: None,
            starting_commit: None,
            source_instance_id: None,
            seed_snapshot: None,
            seed_commit: None,
            environment: Map::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn application_folder_drops_the_public_segment() {
        let p = project(Some("public"), "laravel-app");
        assert_eq!(application(&instance(None), &p), "/srv/workspace");
        assert_eq!(
            web_root(&instance(None), &p).as_deref(),
            Some("/srv/workspace/public")
        );
        let p = project(Some("apps/web/public"), "monorepo");
        assert_eq!(application(&instance(None), &p), "/srv/workspace/apps/web");
        assert_eq!(
            application(&instance(Some("site")), &p),
            "/srv/workspace/site"
        );
        let p = project(Some("."), "laravel-package");
        assert_eq!(application(&instance(None), &p), "/srv/workspace");
        assert_eq!(web_root(&instance(None), &p), None);
        assert!(!serves_web(&p));
    }

    #[test]
    fn env_render_quotes_and_merge_names_own_every_key() {
        let values = Map::from_iter([
            ("APP_NAME".to_owned(), json!("My Shop")),
            ("APP_KEY".to_owned(), json!("base64:abc=")),
            ("Q".to_owned(), json!("a\"b")),
        ]);
        assert_eq!(
            render_env(&values),
            "APP_KEY=base64:abc=\nAPP_NAME=\"My Shop\"\nQ=\"a\\\"b\"\n"
        );
        let mut i = instance(None);
        i.environment = values;
        i.domain = Some("feature.shop.orbit".into());
        let names = merge_names(&i, Some("shop.orbit".into()));
        assert_eq!(names["own"], json!(["APP_KEY", "APP_NAME", "Q"]));
        assert_eq!(
            names["hosts"],
            json!({"from": ["shop.orbit"], "to": "feature.shop.orbit"})
        );
    }

    #[test]
    fn interrupted_instance_operations_fail_their_instance() {
        let conn = db::open(":memory:").unwrap();
        db::insert_node(&conn, "n1", "h", &[], Utc::now()).unwrap();
        let pid = crate::db::instances::tests::project(&conn, "shop");
        let i = idb::insert(
            &conn,
            &idb::NewInstance {
                project_id: pid,
                node: "n1".into(),
                name: "default".into(),
                branch: None,
                root: None,
                domain: None,
                source_instance_id: None,
                environment: Map::new(),
            },
            Utc::now(),
        )
        .unwrap();
        let op = Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: CREATE.into(),
            input: json!({"instance_id": i.id}),
            status: db::Status::Failed,
            result: None,
            error: None,
            created_at: Utc::now(),
            finished_at: None,
        };
        interrupted(&conn, &op).unwrap();
        assert_eq!(
            idb::get(&conn, i.id).unwrap().unwrap().status,
            status::FAILED
        );
    }
}
