//! `role.add` and `role.remove`: the node takes on or drops a role.
//!
//! The steps of each role live in [`super::roles`]. The agent records each role it installed
//! as a file under `/var/lib/<prefix>/agent/roles/`, so a removal keeps the parts another
//! installed role still uses. The file holds the plan digest of the role's last successful apply
//! ([`roles::check::plan_digest`]), so a converge can skip a role whose steps did not change. One
//! role action runs at a time on a node: each holds the
//! exclusive lock `/var/lib/<prefix>/agent/roles.lock` (`orbit-host`'s `lock_exclusive`), as
//! apt, Caddy and the role records are shared.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use orbit_proto::is_role;
use serde_json::{Value, json};

use super::{
    Context,
    roles::{self, Settings, Step, check},
};

/// Parses optional `params.settings` as validated [`orbit_proto::RoleSettings`].
pub(crate) fn parse_settings(params: &Value) -> Result<Option<orbit_proto::RoleSettings>, String> {
    match params.get("settings") {
        None | Some(Value::Null) => Ok(None),
        Some(val) => {
            let rs: orbit_proto::RoleSettings = serde_json::from_value(val.clone())
                .map_err(|e| format!("invalid settings: {e}"))?;
            rs.validate()
                .map_err(|e| format!("invalid settings: {e}"))?;
            Ok(Some(rs))
        }
    }
}

/// Replaces `<state>/role-settings.json` as a whole with `settings` (or empty defaults when
/// omitted) while the caller holds the role lock, and returns the resulting effective settings
/// with no fallback to startup values for `RoleSettings`-owned fields.
pub(crate) fn resolve_settings(
    base: &Settings,
    settings: Option<orbit_proto::RoleSettings>,
) -> Result<Settings, String> {
    let rs = settings.unwrap_or_default();
    base.save_role_settings(&rs)?;
    Ok(base.with_role_settings(&rs))
}

/// Params `{"role": ..., "settings"?: {...}}`. Installs and starts what the role needs.
pub fn add(ctx: &Context, params: &Value) -> Result<Value, String> {
    let role = role_param(params)?;
    let requested = parse_settings(params)?;
    let _lock = lock(&ctx.roles)?;
    let s = resolve_settings(&ctx.roles, requested)?;
    let steps = apply(
        &s,
        role,
        &roles::install(role, &s),
        &mut roles::Run::default(),
    )?;
    Ok(report(role, "installed", steps))
}

/// Runs a role's install `steps` within `run` and records their digest in the role mark. An
/// existing mark is emptied first, so a failed or interrupted run leaves the role installed but
/// with no record, and the next converge runs it again. Paths changed earlier in `run` (by another
/// role of the same converge) restart this role's services too. The caller holds the role lock.
pub fn apply(
    s: &Settings,
    role: &str,
    steps: &[Step],
    run: &mut roles::Run,
) -> Result<Vec<Value>, String> {
    let marks = s.role_marks();
    let mark = format!("{marks}/{role}");
    if Path::new(&mark).exists() {
        write_mark(&mark, "")?;
    }
    let report = run.steps(steps)?;
    fs::create_dir_all(&marks).map_err(|e| format!("create {marks}: {e}"))?;
    write_mark(&mark, &check::plan_digest(steps))?;
    Ok(report)
}

/// The plan digest of the role's last successful apply, if its mark holds one.
pub fn applied(s: &Settings, role: &str) -> Option<String> {
    let digest = fs::read_to_string(format!("{}/{role}", s.role_marks())).ok()?;
    let digest = digest.trim();
    (!digest.is_empty()).then(|| digest.to_string())
}

/// Writes a mark through a new file and a rename; only root reads it.
fn write_mark(mark: &str, digest: &str) -> Result<(), String> {
    let tmp = format!("{mark}.new");
    let written = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(digest.as_bytes()))
        .and_then(|()| fs::rename(&tmp, mark));
    written.map_err(|e| format!("record {mark}: {e}"))
}

/// Params `{"role": ..., "purge": bool}`. Stops and removes what the role installed. Data a
/// role keeps (the PostgreSQL volume and password) goes only with `purge: true`.
pub fn remove(ctx: &Context, params: &Value) -> Result<Value, String> {
    let role = role_param(params)?;
    let purge = match &params["purge"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        _ => return Err("params.purge must be a boolean".into()),
    };
    let _lock = lock(&ctx.roles)?;
    let s = &ctx.roles.effective();
    let remaining = installed_roles(&s.role_marks())
        .into_iter()
        .filter(|r| r != role)
        .collect::<Vec<_>>();
    let steps = roles::run(&roles::uninstall(role, &remaining, purge, s))?;
    let mark = format!("{}/{role}", s.role_marks());
    match fs::remove_file(&mark) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("forget role {role}: {e}")),
    }
    let vpn = if role == "vpn" {
        Some(super::vpn::role_removed(ctx, purge)?)
    } else {
        None
    };
    let mut out = report(role, "removed", steps);
    if let Some(vpn) = vpn {
        out["vpn"] = vpn;
    }
    out["purged"] = json!(purge);
    out["kept_for"] = json!(remaining);
    Ok(out)
}

/// Takes the node's role lock; it holds until the returned guard drops.
pub fn lock(s: &roles::Settings) -> Result<orbit_host::FileLock, String> {
    fs::create_dir_all(&s.state).map_err(|e| format!("create {}: {e}", s.state))?;
    let path = format!("{}/roles.lock", s.state);
    orbit_host::lock_exclusive(&orbit_host::NodeSystem::new(), &path, orbit_host::LOCK_WAIT)
        .map_err(|f| format!("{}: {}", f.code, f.detail))
}

fn report(role: &str, done: &str, steps: Vec<Value>) -> Value {
    let changed = steps.iter().filter(|s| s["changed"] == true).count();
    json!({"role": role, done: true, "changed": changed, "steps": steps})
}

/// The roles recorded under `dir`. A missing folder means none.
pub fn installed_roles(dir: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut roles: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|r| is_role(r))
        .collect();
    roles.sort();
    roles
}

fn role_param(params: &Value) -> Result<&str, String> {
    let role = params["role"].as_str().ok_or("params.role is required")?;
    if !is_role(role) {
        return Err(format!("unknown role: {role}"));
    }
    Ok(role)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_roles_reads_only_known_roles() {
        let dir = std::env::temp_dir().join(format!("orbit-role-marks-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for name in ["websocket", "app-dev", "stray"] {
            fs::write(dir.join(name), b"").unwrap();
        }
        assert_eq!(
            installed_roles(dir.to_str().unwrap()),
            ["app-dev", "websocket"]
        );
        fs::remove_dir_all(&dir).unwrap();
        assert!(installed_roles(dir.to_str().unwrap()).is_empty());
    }

    #[test]
    fn a_role_action_waits_for_the_one_holding_the_lock() {
        let mut settings = crate::executor::roles::tests::settings("orbit");
        settings.state = std::env::temp_dir()
            .join(format!("orbit-role-lock-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let held = lock(&settings).expect("the first lock");
        let path = format!("{}/roles.lock", settings.state);
        let second = orbit_host::lock_exclusive(
            &orbit_host::NodeSystem::new(),
            &path,
            std::time::Duration::from_millis(300),
        );
        assert_eq!(second.map(drop).map_err(|f| f.code), Err("host.lock_busy"));
        drop(held);
        assert!(lock(&settings).is_ok());
        fs::remove_dir_all(&settings.state).unwrap();
    }

    #[test]
    fn apply_records_the_plan_digest_only_after_success() {
        let mut s = roles::tests::settings("orbit");
        s.state = std::env::temp_dir()
            .join(format!("orbit-role-apply-{}", std::process::id()))
            .to_str()
            .unwrap()
            .into();
        let ok = [Step::Script {
            name: "noop",
            body: "echo unchanged",
            args: vec![],
            user: None,
        }];
        apply(&s, "websocket", &ok, &mut roles::Run::default()).unwrap();
        assert_eq!(applied(&s, "websocket"), Some(check::plan_digest(&ok)));

        let failing = [Step::Script {
            name: "boom",
            body: "exit 1",
            args: vec![],
            user: None,
        }];
        assert!(apply(&s, "websocket", &failing, &mut roles::Run::default()).is_err());
        assert_eq!(applied(&s, "websocket"), None);
        assert_eq!(installed_roles(&s.role_marks()), ["websocket"]);
        fs::remove_dir_all(&s.state).unwrap();
    }

    #[test]
    fn resolve_settings_persists_role_settings_and_overlays_effective_settings() {
        let mut base = roles::tests::settings("orbit-omega");
        base.state = std::env::temp_dir()
            .join(format!("orbit-role-settings-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        let rs = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8444),
            instance_project: Some("omega-instances".into()),
            instance_pool: Some("omega-instances".into()),
            zfs_parent_dataset: Some("fast".into()),
            zfs_arc_max: Some(4 * 1024 * 1024 * 1024),
            mailpit_smtp_port: Some(1125),
            mailpit_ui_port: Some(8125),
        };
        let eff = resolve_settings(&base, Some(rs.clone())).unwrap();
        assert_eq!(eff.http_port, 8480);
        assert_eq!(eff.https_port, 8444);
        assert_eq!(
            roles::instances::project(&base, roles::runtime::Flavor::Development),
            "omega-instances"
        );
        assert_eq!(
            roles::instances::pool(&base, roles::runtime::Flavor::Development),
            "omega-instances"
        );
        // Reloading from disk via base.effective() sees the exact same values.
        let reloaded = base.effective();
        assert_eq!(reloaded.http_port, 8480);
        assert_eq!(reloaded.zfs_parent_dataset.as_deref(), Some("fast"));
        assert_eq!(reloaded.zfs_arc_max, Some(4 * 1024 * 1024 * 1024));
        assert_eq!(reloaded.role_settings_digest(), rs.digest());
        fs::remove_dir_all(&base.state).unwrap();
    }

    #[test]
    fn resolve_settings_clears_only_override_and_single_override_without_startup_fallback() {
        let mut base = roles::tests::settings("orbit-omega");
        base.state = std::env::temp_dir()
            .join(format!("orbit-role-clear-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        // Simulate startup settings seeded from node:add before any clear.
        base.http_port = 8480;
        base.https_port = 8444;
        base.mailpit_smtp_port = 1125;
        base.mailpit_ui_port = 8125;
        base.instance_project = Some("omega-instances".into());
        base.instance_pool = Some("omega-instances".into());
        base.zfs_parent_dataset = Some("fast".into());
        base.zfs_arc_max = Some(4 * 1024 * 1024 * 1024);

        let initial = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8444),
            mailpit_smtp_port: Some(1125),
            mailpit_ui_port: Some(8125),
            instance_project: Some("omega-instances".into()),
            instance_pool: Some("omega-instances".into()),
            zfs_parent_dataset: Some("fast".into()),
            zfs_arc_max: Some(4 * 1024 * 1024 * 1024),
        };
        resolve_settings(&base, Some(initial)).unwrap();

        // Scenario (b): clearing one field (mailpit_smtp_port) while others remain must reset it
        // to Orbit's default (1025), never fall back to the node:add startup value (1125).
        let partial = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8444),
            mailpit_smtp_port: None,
            mailpit_ui_port: Some(8125),
            instance_project: Some("omega-instances".into()),
            instance_pool: Some("omega-instances".into()),
            zfs_parent_dataset: Some("fast".into()),
            zfs_arc_max: None,
        };
        let eff = resolve_settings(&base, Some(partial.clone())).unwrap();
        assert_eq!(eff.http_port, 8480);
        assert_eq!(eff.mailpit_smtp_port, 1025);
        assert_eq!(eff.mailpit_ui_port, 8125);
        assert_eq!(eff.zfs_arc_max, None);
        let reloaded = base.effective();
        assert_eq!(reloaded.http_port, 8480);
        assert_eq!(reloaded.mailpit_smtp_port, 1025);
        assert_eq!(reloaded.zfs_arc_max, None);

        // Scenario (a): clearing the remaining overrides (empty RoleSettings) replaces
        // role-settings.json as a whole and resets every RoleSettings-owned field to its default.
        let empty = orbit_proto::RoleSettings::default();
        let eff = resolve_settings(&base, Some(empty.clone())).unwrap();
        assert_eq!(eff.http_port, 80);
        assert_eq!(eff.https_port, 443);
        assert_eq!(eff.mailpit_smtp_port, 1025);
        assert_eq!(eff.mailpit_ui_port, 8025);
        assert_eq!(eff.instance_project, None);
        assert_eq!(eff.instance_pool, None);
        assert_eq!(eff.zfs_parent_dataset, None);
        assert_eq!(eff.zfs_arc_max, None);
        let reloaded = base.effective();
        assert_eq!(reloaded.http_port, 80);
        assert_eq!(reloaded.https_port, 443);
        assert_eq!(reloaded.mailpit_smtp_port, 1025);
        assert_eq!(reloaded.instance_project, None);

        // Omitting settings (None) also replaces role-settings.json with defaults instead of
        // keeping the previous file.
        resolve_settings(
            &base,
            Some(orbit_proto::RoleSettings {
                caddy_http_port: Some(8480),
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(base.effective().http_port, 8480);
        let eff = resolve_settings(&base, None).unwrap();
        assert_eq!(eff.http_port, 80);
        assert_eq!(base.effective().http_port, 80);
        assert_eq!(
            base.effective().role_settings_digest(),
            orbit_proto::RoleSettings::default().digest()
        );

        fs::remove_dir_all(&base.state).unwrap();
    }

    #[test]
    fn persisted_beast_role_settings_survive_agent_restart_and_converge() {
        let mut beast = roles::tests::settings("orbit-omega");
        beast.state = std::env::temp_dir()
            .join(format!("orbit-beast-settings-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        let beast_rs = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8444),
            instance_project: Some("omega-instances".into()),
            instance_pool: Some("omega-instances".into()),
            zfs_parent_dataset: Some("fast".into()),
            zfs_arc_max: None,
            mailpit_smtp_port: Some(1125),
            mailpit_ui_port: Some(8125),
        };
        beast.save_role_settings(&beast_rs).unwrap();

        // A freshly started agent builds Settings with Orbit defaults (no RoleSettings env vars)
        // and reads Beast's persisted role-settings.json through effective().
        let eff = beast.effective();
        assert_eq!(eff.http_port, 8480);
        assert_eq!(eff.https_port, 8444);
        assert_eq!(eff.instance_project.as_deref(), Some("omega-instances"));
        assert_eq!(eff.instance_pool.as_deref(), Some("omega-instances"));
        assert_eq!(eff.zfs_parent_dataset.as_deref(), Some("fast"));
        assert_eq!(eff.zfs_arc_max, None);
        assert_eq!(eff.mailpit_smtp_port, 1125);
        assert_eq!(eff.mailpit_ui_port, 8125);
        assert_eq!(eff.role_settings_digest(), beast_rs.digest());

        // Converging with Gateway's stored Beast settings keeps every value unchanged.
        let converged = resolve_settings(&beast, Some(beast_rs.clone())).unwrap();
        assert_eq!(converged.http_port, 8480);
        assert_eq!(converged.https_port, 8444);
        assert_eq!(converged.mailpit_smtp_port, 1125);
        assert_eq!(converged.mailpit_ui_port, 8125);
        assert_eq!(
            converged.instance_project.as_deref(),
            Some("omega-instances")
        );
        assert_eq!(converged.instance_pool.as_deref(), Some("omega-instances"));
        assert_eq!(converged.zfs_parent_dataset.as_deref(), Some("fast"));

        fs::remove_dir_all(&beast.state).unwrap();
    }
}
