//! `node.converge`: converges the roles the Gateway names (`node.role_converge` each), in order.
//!
//! The Gateway sends only roles whose reported state is not in sync. The agent reads the node
//! once more and skips a role that is in sync by now, unless `full`. A role that runs repeats its
//! install steps, and each step does its own work only when its result is not in place. The first
//! failing role stops the run; later roles do not run. The answer carries each role's outcome
//! and the node's fresh state, so the Gateway records it without waiting for the observer.

use std::time::Instant;

use orbit_proto::is_role;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Context, role, roles};
use crate::observer::state::observe;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    roles: Vec<String>,
    #[serde(default)]
    full: bool,
}

/// Params `{"roles": [...], "full": bool}`.
pub fn converge(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p = Params::deserialize(params).map_err(|e| format!("invalid params: {e}"))?;
    if let Some(bad) = p.roles.iter().find(|r| !is_role(r)) {
        return Err(format!("unknown role: {bad}"));
    }
    let s = &ctx.roles;
    let _lock = role::lock(s)?;
    let before = observe(s, &ctx.node, &ctx.session_key);
    let mut outcomes = Map::new();
    for name in &p.roles {
        if !p.full && before.roles.get(name).is_some_and(|r| r.in_sync()) {
            outcomes.insert(name.clone(), json!({"status": "unchanged"}));
            continue;
        }
        let started = Instant::now();
        let outcome = role_outcome(role::apply(s, name, &roles::install(name, s)), started);
        let failed = outcome["status"] == "failed";
        outcomes.insert(name.clone(), outcome);
        if failed {
            break;
        }
    }
    let state = observe(s, &ctx.node, &ctx.session_key);
    Ok(json!({"roles": outcomes, "state": state}))
}

fn role_outcome(result: Result<Vec<Value>, String>, started: Instant) -> Value {
    let duration_ms = started.elapsed().as_millis() as u64;
    match result {
        Ok(steps) => {
            let changed: Vec<&Value> = steps
                .iter()
                .filter(|st| st["changed"] == true)
                .map(|st| &st["step"])
                .collect();
            json!({
                "status": "converged",
                "steps": steps.len(),
                "changed": changed,
                "duration_ms": duration_ms,
            })
        }
        Err(error) => {
            let mut out = json!({
                "status": "failed",
                "error": error,
                "duration_ms": duration_ms,
            });
            if let Some(code) = roles::error_code(&error) {
                out["error_code"] = json!(code);
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::tests::ctx;

    #[test]
    fn an_in_sync_role_is_skipped_unless_full() {
        let ctx = ctx();
        // gateway installs nothing, so converging it touches nothing on the host.
        let out = converge(&ctx, &json!({"roles": ["gateway"]})).unwrap();
        assert_eq!(out["roles"]["gateway"]["status"], "converged");
        assert!(out["state"]["roles"]["gateway"]["applied"].is_string());

        let out = converge(&ctx, &json!({"roles": ["gateway"]})).unwrap();
        assert_eq!(out["roles"]["gateway"]["status"], "unchanged");

        let out = converge(&ctx, &json!({"roles": ["gateway"], "full": true})).unwrap();
        assert_eq!(out["roles"]["gateway"]["status"], "converged");
        std::fs::remove_dir_all(&ctx.roles.state).unwrap();
    }

    #[test]
    fn refuses_unknown_roles_and_fields() {
        let ctx = ctx();
        assert_eq!(
            converge(&ctx, &json!({"roles": ["nope"]})).unwrap_err(),
            "unknown role: nope"
        );
        assert!(converge(&ctx, &json!({"roles": [], "base": true})).is_err());
        assert!(converge(&ctx, &json!({})).is_err());
    }

    #[test]
    fn prerequisite_conflict_surfaces_error_code_in_converge_result() {
        let ctx = ctx();
        let dir = std::env::temp_dir().join(format!(
            "orbit-agent-converge-conflict-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("not-a-file");
        std::fs::create_dir(&bad).unwrap();
        let steps = [roles::Step::File {
            owned: roles::Owned::root(bad.to_str().unwrap(), 0o644),
            content: "hello\n".into(),
            check: None,
        }];
        let out = role_outcome(role::apply(&ctx.roles, "websocket", &steps), Instant::now());
        assert_eq!(out["status"], "failed");
        assert_eq!(out["error_code"], roles::PREREQUISITE_CONFLICT);
        assert!(
            out["error"]
                .as_str()
                .unwrap()
                .starts_with(roles::PREREQUISITE_CONFLICT),
            "{out}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&ctx.roles.state).unwrap();
    }
}
