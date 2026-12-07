//! `role.add` and `role.remove`: the node takes on or drops a role.
//!
//! The steps of each role live in [`super::roles`]. The agent records each role it installed
//! as an empty file under `/var/lib/<prefix>/agent/roles/`, so a removal keeps the parts
//! another installed role still uses. One role action runs at a time on a node: each holds the
//! exclusive lock `/var/lib/<prefix>/agent/roles.lock` (`orbit-host`'s `lock_exclusive`), as
//! apt, Caddy and the role records are shared.

use std::fs;

use orbit_proto::is_role;
use serde_json::{Value, json};

use super::{Context, roles};

/// Params `{"role": ...}`. Installs and starts what the role needs.
pub fn add(ctx: &Context, params: &Value) -> Result<Value, String> {
    let role = role_param(params)?;
    let s = &ctx.roles;
    let _lock = lock(s)?;
    let steps = roles::run(&roles::install(role, s))?;
    let marks = s.role_marks();
    fs::create_dir_all(&marks).map_err(|e| format!("create {marks}: {e}"))?;
    fs::write(format!("{marks}/{role}"), b"").map_err(|e| format!("record role {role}: {e}"))?;
    Ok(report(role, "installed", steps))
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
    let s = &ctx.roles;
    let _lock = lock(s)?;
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

/// Takes the node's role lock; it holds until the returned file drops.
fn lock(s: &roles::Settings) -> Result<fs::File, String> {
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
fn installed_roles(dir: &str) -> Vec<String> {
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
}
