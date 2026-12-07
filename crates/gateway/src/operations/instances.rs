//! The Instance Operations. The Gateway renders every value and sends one action per machine phase, as Orbit's engine
//! sends one order per phase:
//!
//! - `instance.create`: `instance.create` (the container and its checkout), `instance.run_steps` (the Project's setup
//!   steps), `instance.start` (FrankenPHP and the Project processes), the Instance's Route (`route.caddy_converge`) and,
//!   for the Project's default, `instance.seed`. A failed create withdraws the Route.
//! - `instance.destroy`: the Instance's Routes go from the node's Caddy (`route.caddy_converge`), then `instance.destroy`,
//!   then the records go; its attachments go with it.
//!
//! A failed Operation leaves the Instance `failed`, to destroy and create again.

use std::time::Instant;

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Map, Value, json};

use super::{JobResult, db_err, require_online, send_action};
use std::collections::BTreeSet;

use super::attach;
use crate::{
    AppState,
    db::{
        Operation,
        instances::{self as idb, Instance, status},
        projects::{self as pdb, Project},
        routes as rdb,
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
    serves_web_kind(&p.kind)
}

/// [`serves_web`] by the Project's type.
pub fn serves_web_kind(kind: &str) -> bool {
    !matches!(kind, "laravel-package" | "node-package")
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
        out.push_str(&format!("{k}={}\n", render_value(v)));
    }
    out
}

/// One value as its `.env` line holds it after `=`: bare, or double-quoted with `\` and `"` escaped where phpdotenv
/// would otherwise read it differently. A secret.
pub fn render_value(v: &Value) -> String {
    let v = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
    if v.contains([' ', '#', '"', '\'', '$', '\\', '\n']) {
        let escaped = v.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        v
    }
}

/// What a copy's `.env` merge needs from its default: its domain and what it attaches.
#[derive(Debug, Default)]
pub struct SeedSource {
    pub domain: Option<String>,
    /// The key prefixes of the default's attached databases.
    pub prefixes: Vec<String>,
    /// Whether the default attaches a websocket app.
    pub websocket: bool,
}

impl SeedSource {
    pub fn read(conn: &rusqlite::Connection, default: &Instance) -> rusqlite::Result<Self> {
        Ok(Self {
            domain: default.domain.clone(),
            prefixes: crate::db::databases::targets(conn, default.id)?
                .into_iter()
                .map(|t| t.prefix)
                .collect(),
            websocket: crate::db::websockets::target(conn, default.id)?.is_some(),
        })
    }

    /// Orbit's seed merge lists (`gw:families/instance/alias_intents/attachments.rs`, `seed_merge`): a copy drops every
    /// key of its default's attachments, and the values of their credentials may not reach it under any key. Omega has no
    /// shared attachments and only PostgreSQL, so every attachment counts and its database name is guarded too.
    pub fn drop_and_guard(&self) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut drop = BTreeSet::new();
        let mut guard = BTreeSet::new();
        for prefix in &self.prefixes {
            let key = |suffix: &str| format!("{prefix}_{suffix}");
            drop.extend(
                attach::DATABASE_SUFFIXES
                    .iter()
                    .chain(&["URL"])
                    .map(|s| key(s)),
            );
            guard.extend(["USERNAME", "PASSWORD", "DATABASE"].map(key));
        }
        if self.websocket {
            drop.extend(attach::REVERB_KEYS.map(str::to_owned));
            guard.insert("REVERB_APP_SECRET".to_owned());
        }
        (drop, guard)
    }
}

/// The names the node merges the render with (Orbit's `cloneKeys`): the Instance owns every key the Gateway renders; a
/// copy drops and guards its default's attachment keys, and its values that name its default's domain move to its own.
pub fn merge_names(i: &Instance, source: Option<&SeedSource>) -> Value {
    let (drop, guard) = source.map(SeedSource::drop_and_guard).unwrap_or_default();
    let from: Vec<&String> = source.and_then(|s| s.domain.as_ref()).into_iter().collect();
    let mut own: Vec<_> = i.environment.keys().collect();
    own.sort();
    json!({
        "own": own,
        "drop": drop,
        "guard": guard,
        "hosts": {"from": from, "to": i.domain},
    })
}

/// instance.create: makes the container and its checkout, runs the setup steps, starts the Instance, and seeds a
/// default. Every phase's seconds go into the result.
pub async fn create(state: AppState, id: i64) -> JobResult {
    let res = create_phases(&state, id).await;
    let next = if res.is_ok() {
        status::ACTIVE
    } else {
        status::FAILED
    };
    idb::set_status(&state.db.lock().unwrap(), id, next, Utc::now()).map_err(db_err)?;
    match res {
        Ok(out) => Ok(out),
        // As Orbit: a failed create withdraws the Instance's Route; the record stays for the destroy.
        Err(e) => match withdraw_routes(&state, id, false).await {
            Ok(()) => Err(e),
            Err(w) => Err(format!("{e}; withdrawing the Route also failed: {w}")),
        },
    }
}

/// Marks the Instance's pending Routes active and renders the node's Caddy. Answers the Instance's own domain, if any.
async fn publish_routes(state: &AppState, i: &Instance) -> Result<Option<String>, String> {
    let ids: Vec<i64> = {
        let conn = state.db.lock().unwrap();
        rdb::for_instance(&conn, i.id)
            .map_err(db_err)?
            .into_iter()
            .filter(|r| r.status == "pending")
            .map(|r| r.id)
            .collect()
    };
    if ids.is_empty() {
        return Ok(None);
    }
    crate::api::routes::converge(state, &i.node, None)
        .await
        .map_err(|e| format!("route: {e}"))?;
    let conn = state.db.lock().unwrap();
    for id in ids {
        rdb::set_status(&conn, id, "active", Utc::now()).map_err(db_err)?;
    }
    Ok(i.domain.clone())
}

/// Takes the Instance's Routes off its node's Caddy: `failed` after a failed create, so the domain stays reserved for the
/// destroy, and deleted when the Instance goes. A failed converge leaves each Route as it was.
async fn withdraw_routes(state: &AppState, id: i64, delete: bool) -> Result<(), String> {
    let (node, routes) = {
        let conn = state.db.lock().unwrap();
        let Some(i) = idb::get(&conn, id).map_err(db_err)? else {
            return Ok(());
        };
        (i.node, rdb::for_instance(&conn, id).map_err(db_err)?)
    };
    if routes.is_empty() {
        return Ok(());
    }
    require_online(state, &node)?;
    {
        let conn = state.db.lock().unwrap();
        for r in &routes {
            rdb::set_status(&conn, r.id, "removing", Utc::now()).map_err(db_err)?;
        }
    }
    let res = crate::api::routes::converge(state, &node, None).await;
    let conn = state.db.lock().unwrap();
    for r in &routes {
        match (&res, delete) {
            (Ok(_), true) => rdb::delete(&conn, r.id),
            (Ok(_), false) => rdb::set_status(&conn, r.id, "failed", Utc::now()),
            (Err(_), _) => rdb::set_status(&conn, r.id, &r.status, Utc::now()),
        }
        .map_err(db_err)?;
    }
    res.map(|_| ()).map_err(|e| format!("route: {e}"))
}

async fn create_phases(state: &AppState, id: i64) -> JobResult {
    let started = Instant::now();
    let mut phases = Map::new();
    let (i, p) = load(state, id)?;
    require_online(state, &i.node)?;
    let mut seed_source = None;
    let source = match i.source_instance_id {
        None => Value::Null,
        Some(src) => {
            let conn = state.db.lock().unwrap();
            let d = idb::get(&conn, src)
                .map_err(db_err)?
                .ok_or("the default Instance was removed")?;
            seed_source = Some(SeedSource::read(&conn, &d).map_err(db_err)?);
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
        "environment": {"content": render_env(&i.environment), "merge": merge_names(&i, seed_source.as_ref())},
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

    // The Instance's own Route, reserved at admission, goes live now that FrankenPHP answers.
    let t = Instant::now();
    let route = publish_routes(state, &i).await?;
    if route.is_some() {
        phases.insert("route".into(), json!(secs(t)));
    }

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
        "route": route,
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
        // The Routes go first, so Caddy never proxies to a container that is gone. The attachments go with the record:
        // the container and its `.env` go too.
        withdraw_routes(&state, id, true).await?;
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
        let source = SeedSource {
            domain: Some("shop.orbit".into()),
            ..Default::default()
        };
        let names = merge_names(&i, Some(&source));
        assert_eq!(names["own"], json!(["APP_KEY", "APP_NAME", "Q"]));
        assert_eq!(names["drop"], json!([]));
        assert_eq!(
            names["hosts"],
            json!({"from": ["shop.orbit"], "to": "feature.shop.orbit"})
        );
        assert_eq!(merge_names(&i, None)["hosts"]["from"], json!([]));
    }

    // Ported from Orbit's `seed_merge` rules: the default's attachment keys are dropped and its credentials guarded.
    #[test]
    fn a_copy_drops_and_guards_its_defaults_attachment_keys() {
        let source = SeedSource {
            domain: None,
            prefixes: vec!["DB".into(), "REPORTING".into()],
            websocket: true,
        };
        let (drop, guard) = source.drop_and_guard();
        for key in [
            "DB_CONNECTION",
            "DB_HOST",
            "DB_PORT",
            "DB_DATABASE",
            "DB_USERNAME",
            "DB_PASSWORD",
            "DB_URL",
            "REPORTING_HOST",
            "BROADCAST_CONNECTION",
            "REVERB_APP_SECRET",
            "REVERB_HOST",
        ] {
            assert!(drop.contains(key), "{key}");
        }
        assert_eq!(drop.len(), 7 + 7 + 7);
        assert_eq!(
            guard.into_iter().collect::<Vec<_>>(),
            [
                "DB_DATABASE",
                "DB_PASSWORD",
                "DB_USERNAME",
                "REPORTING_DATABASE",
                "REPORTING_PASSWORD",
                "REPORTING_USERNAME",
                "REVERB_APP_SECRET"
            ]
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
