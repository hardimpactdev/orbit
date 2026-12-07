//! `node.role_relocate`: moves a role from one node to another with one active holder throughout. The target takes the
//! role first (`role.add`); for `websocket` it then applies the app registry, so Reverb serves every app there; only then
//! does the source give the role up (`role.remove`, without purge). A failure before the removal leaves the role active
//! on the source, so the role is never without a holder.
//!
//! Ported from Orbit's `AdmitNodeRoleOperationAction::relocate` and `NodeRoleRelocateInput` (admission in
//! `api::node_settings`); the steps are Omega's role actions, not Orbit's Swamp run.
//!
//! `ingress` (Orbit's `NativeNodeRoleRelocateInput::ingress` and `docs/cli/node/role-relocate.mmd`): the target takes
//! the role (its Caddy), then serves every public site the source serves, each marked with `Orbit-Ingress: <target>`.
//! Public DNS is the operator's; the run watches it ([`super::ingress_watch`]) until every public name reaches the
//! target, waits one more TTL, then publishes the sites again without the mark, withdraws them from the source and
//! removes the role there. Until the watch passes, the source keeps the role and keeps serving; a watch that times out
//! fails the run with `ingress.dns_unchanged` and changes nothing on the source. There is no `--keep-source`: the old
//! ingress goes by itself once DNS names the new one.

use chrono::Utc;
use serde_json::{Value, json};

use super::{JobResult, apply_role, db_err, ingress_watch, role_remove, send_action};
use crate::{
    AppState,
    api::caddy::publish_params,
    db::{self, caddy as cdb},
};
use orbit_proto::action;

pub const KIND: &str = "node.role_relocate";

/// The roles a relocate moves.
pub const RELOCATABLE: &[&str] = &["gateway", "websocket", "ingress"];

pub async fn job(state: AppState, role: String, from: String, to: String) -> JobResult {
    if role == "ingress" {
        let cfg = ingress_watch::Config::from_env()?;
        return ingress(state, from, to, cfg).await;
    }
    let target = apply_role(&state, &to, &role).await?;
    let registry = if role == "websocket" {
        crate::api::websockets::apply_on(state.clone(), to.clone())
            .await
            .map_err(|e| format!("websocket registry on {to}: {e}"))?
    } else {
        Value::Null
    };
    db::set_role(&from, &role, "removing", Utc::now())
        .await
        .map_err(db_err)?;
    let source = role_remove(state, from.clone(), role.clone(), false, "active".into()).await?;
    Ok(
        json!({"role": role, "from": from, "to": to, "target": target, "registry": registry, "source": source}),
    )
}

/// The public host names the sites serve: no wildcards, no addresses.
pub fn public_names(sites: &Value) -> Vec<String> {
    let mut names: Vec<String> = sites
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["hosts"].as_array().cloned().unwrap_or_default())
        .filter_map(|h| h.as_str().map(str::to_owned))
        .filter(|h| !h.contains('*') && h.contains('.') && h.parse::<std::net::IpAddr>().is_err())
        .collect();
    names.sort();
    names.dedup();
    names
}

async fn ingress(
    state: AppState,
    from: String,
    to: String,
    cfg: ingress_watch::Config,
) -> JobResult {
    let source = cdb::get(&from)
        .await
        .map_err(db_err)?
        .filter(|a| a.status != cdb::status::RESTORED)
        .ok_or(
            "ingress.sites_unknown: Orbit does not serve the source's sites; adopt its Caddy first",
        )?;
    let target = apply_role(&state, &to, "ingress").await?;
    let marked = send_action(
        &state,
        &to,
        action::CADDY_ADOPTED_PUBLISH,
        publish_params(&source.sites, Some(&to)),
    )
    .await?;
    let names = public_names(&source.sites);
    // Until the watch passes, the source keeps the role and serves; the target's sites wait unseen.
    let watched = ingress_watch::watch(&cfg, &names, &to).await?;
    let published = send_action(
        &state,
        &to,
        action::CADDY_ADOPTED_PUBLISH,
        publish_params(&source.sites, None),
    )
    .await?;
    cdb::record_relocated(&to, &source, Utc::now())
        .await
        .map_err(db_err)?;
    db::set_role(&from, "ingress", "removing", Utc::now())
        .await
        .map_err(db_err)?;
    let withdrawn = send_action(
        &state,
        &from,
        action::CADDY_ADOPTED_PUBLISH,
        json!({"sites": []}),
    )
    .await?;
    cdb::set_sites(&from, &json!([]), Utc::now())
        .await
        .map_err(db_err)?;
    let removed = role_remove(
        state,
        from.clone(),
        "ingress".into(),
        false,
        "active".into(),
    )
    .await?;
    Ok(json!({
        "role": "ingress", "from": from, "to": to, "target": target, "marked": marked, "watch": watched,
        "published": published, "withdrawn": withdrawn, "source": removed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_watch_follows_every_public_name_once() {
        let sites = json!([
            {"name": "route-389", "hosts": ["nckrtl.com"]},
            {"name": "a", "hosts": ["mealou.app", "*.mealou.app", "10.0.0.8"]},
            {"name": "b", "hosts": ["nckrtl.com", "localhost"]},
        ]);
        assert_eq!(public_names(&sites), ["mealou.app", "nckrtl.com"]);
    }
}
