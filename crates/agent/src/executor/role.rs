//! `role.add` and `role.remove`: the node takes on or drops a role.

use orbit_omega_proto::is_role;
use serde_json::{Value, json};

use super::Context;

pub fn add(_ctx: &Context, params: &Value) -> Result<Value, String> {
    let role = role_param(params)?;
    install(role)?;
    Ok(json!({"role": role, "installed": false}))
}

pub fn remove(_ctx: &Context, params: &Value) -> Result<Value, String> {
    let role = role_param(params)?;
    uninstall(role)?;
    Ok(json!({"role": role, "uninstalled": false}))
}

/// Installs the software a role needs.
///
/// Slice 1 only acknowledges the role. Slice 2 puts the per-role install here
/// (`match role { "database" => ..., "websocket" => ..., ... }`).
fn install(_role: &str) -> Result<(), String> {
    Ok(())
}

/// Removes the software a role installed. Slice 2, like [`install`].
fn uninstall(_role: &str) -> Result<(), String> {
    Ok(())
}

fn role_param(params: &Value) -> Result<&str, String> {
    let role = params["role"].as_str().ok_or("params.role is required")?;
    if !is_role(role) {
        return Err(format!("unknown role: {role}"));
    }
    Ok(role)
}
