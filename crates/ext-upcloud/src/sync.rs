//! Serialize by server across interactive selection, host changes, restart and drift repair.
use orbit_extension::{Host, HostResult, Refusal};
use orbit_hub_core::upcloud_client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    SLUG, paused, policy,
    provider::{self, Inventory, Policy},
    stale, storage,
    store::{self, Credentials, Selection},
};

struct Plan {
    inventory: Inventory,
    scope: policy::Scope,
    web_approval: policy::StoredWebApproval,
    coverage: policy::UdpReturnCoverage,
    before: Policy,
    desired: Policy,
    fingerprint: String,
}

async fn inspect(s: &Selection, c: &Credentials) -> HostResult<Plan> {
    s.profile.validate()?;
    let host = policy::observe(&s.node, &s.profile, s.web_context).await?;
    let read = provider::read(&c.token, &s.profile, &host.node).await;
    store::connection(
        &c.generation,
        if read.is_ok() {
            "read_verified"
        } else {
            "check_failed"
        },
    )
    .await?;
    let (inventory, before) = read?;
    let scope = host.scope(&s.profile, s.approvals.as_ref())?;
    let desired = host.compile(&s.profile, &inventory, &scope, store::staged(s).await?)?;
    let coverage = host.udp_return_coverage(&s.profile, &inventory);
    if s.web_context == policy::WebContext::New
        && coverage.status != policy::CoverageStatus::Covered
    {
        return Err(coverage.refusal());
    }
    if coverage.status != policy::CoverageStatus::Covered {
        tracing::warn!(
            node = s.node,
            status = ?coverage.status,
            gaps = coverage.gaps.len(),
            "UpCloud udp_returns coverage incomplete or uncovered on owned selection"
        );
    }
    let fingerprint = fingerprint(s, &scope, &host, &inventory, &before, &desired);
    Ok(Plan {
        inventory,
        scope,
        web_approval: host.web_approval,
        coverage,
        before,
        desired,
        fingerprint,
    })
}

fn fingerprint(
    s: &Selection,
    scope: &policy::Scope,
    host: &policy::HostPolicy,
    inventory: &Inventory,
    before: &Policy,
    desired: &Policy,
) -> String {
    let input = json!([
        s.node,
        s.profile,
        scope.approvals,
        scope.pending,
        host.node.created_at,
        host.node.settings,
        host.node.roles,
        host.node.host,
        host.node.wireguard_ip,
        host.hub,
        host.node.lan_ip,
        host.exposure,
        inventory,
        before,
        desired
    ]);
    format!("{:x}", Sha256::digest(input.to_string().as_bytes()))
}

// Provider reads can be slow. Do not write after a concurrent role or operator change.
async fn guard_write(s: &Selection, c: &Credentials, plan: &Plan) -> HostResult<()> {
    let host = policy::observe(&s.node, &s.profile, s.web_context).await?;
    let scope = host.scope(&s.profile, Some(&plan.scope.approvals))?;
    let desired = host.compile(&s.profile, &plan.inventory, &scope, store::staged(s).await?)?;
    if fingerprint(s, &scope, &host, &plan.inventory, &plan.before, &desired) != plan.fingerprint {
        return Err(Refusal::conflict(
            "upcloud.host",
            "The host policy changed during the provider check.",
        ));
    }
    store::guard(s, &c.generation).await
}

pub(super) async fn preview(host: &dyn Host, s: &Selection) -> HostResult<Value> {
    s.profile.validate()?;
    let _hold = host.lock(SLUG, &s.profile.uuid).await?;
    let c = store::credentials().await?;
    let plan = inspect(s, &c).await?;
    let expires = store::preview(s, &c.generation, &plan.fingerprint).await?;
    Ok(
        json!({"node":s.node,"profile":s.profile,"preview_id":s.id,"expires_at":expires,
        "inventory":plan.inventory,"current":plan.before.visible(),"desired":plan.desired.visible(),
        "pending_allow_ids":plan.scope.pending,"positions":provider::changes(&plan.before,&plan.desired),
        "adoption_required":plan.before.needs_adoption(),"udp_return_coverage":plan.coverage}),
    )
}

pub(super) async fn show(node: &str) -> HostResult<Value> {
    let mut view = store::history(node).await.map_err(storage)?;
    let selected = store::selected(Some(node)).await.map_err(storage)?;
    let coverage = if let Some(sel) = selected.into_iter().next() {
        let state = laravel::resolve::<orbit_hub_core::AppState>()
            .await
            .map_err(storage)?;
        let observed = state
            .presence
            .is_online(node)
            .then(|| state.node_states.latest(node))
            .flatten();
        Some(policy::evaluate_udp_return_coverage(
            &sel.profile,
            observed.as_ref().and_then(|s| s.time.as_ref()),
            observed.as_ref().and_then(|s| s.dns.as_ref()),
            None,
        ))
    } else {
        None
    };
    view["udp_return_coverage"] = json!(coverage);
    Ok(view)
}

pub(super) async fn select(
    host: &dyn Host,
    s: &mut Selection,
    fingerprint: &str,
    confirmation: &crate::api::Confirmation,
) -> HostResult<Value> {
    let state = laravel::resolve::<orbit_hub_core::AppState>()
        .await
        .map_err(storage)?;
    let _vpn = orbit_hub_nodes::vpn::claim(&state).await;
    let _hold = host.lock(SLUG, &s.profile.uuid).await?;
    let c = store::credentials().await?;
    if !c.manage {
        return Err(paused());
    }
    let plan = inspect(s, &c).await?;
    if plan.fingerprint != fingerprint {
        return Err(stale());
    }
    if plan.before.needs_adoption() && !confirmation.adopt {
        return Err(Refusal::conflict(
            "upcloud.adoption_required",
            "Confirm full ownership of the existing UpCloud policy.",
        ));
    }
    store::own(s, &c.generation, &plan.scope.approvals, plan.web_approval).await?;
    s.web_context = policy::WebContext::Stored(plan.web_approval);
    reconcile(s, &c, Some(plan)).await.map_err(|error| {
        if error.code == "upcloud.paused" {
            error
        } else {
            error.with_details(
                json!({"selection_recorded":true, "provider_verification_pending":true}),
            )
        }
    })?;
    show(&s.node).await
}

async fn apply(s: &Selection, c: &Credentials, plan: &Plan) -> HostResult<()> {
    let token = c.token.expose();
    let uuid = &s.profile.uuid;
    if !plan.before.rules_match(&plan.desired) {
        guard_write(s, c, plan).await?;
        upcloud_client::replace_rules(token, uuid, &plan.desired.rules)
            .await
            .map_err(|_| provider::failure())?;
        // Never enable an unverified chain, even if the replacement was accepted.
        let staged = inspect(s, c).await?;
        if !staged.before.rules_match(&plan.desired)
            || staged.desired != plan.desired
            || staged.inventory != plan.inventory
        {
            return Err(Refusal::conflict(
                "upcloud.staging",
                "The staged chain could not be verified. Orbit left the provider switch unchanged and will recheck the selected server.",
            ));
        }
        if staged.before.matches(&plan.desired) {
            return Ok(());
        }
    }
    guard_write(s, c, plan).await?;
    upcloud_client::set_firewall(token, uuid, true, true, false)
        .await
        .map_err(|_| provider::failure())
}

async fn reconcile(s: &Selection, c: &Credentials, preview: Option<Plan>) -> HostResult<()> {
    let result = async {
        let plan = match preview {
            Some(plan) => plan,
            None => inspect(s, c).await?,
        };
        store::guard(s, &c.generation).await?;
        store::pending_allows(s, &plan.scope.pending).await?;
        if plan.before.matches(&plan.desired) {
            store::persist_web_approval(s, plan.web_approval).await?;
            return store::status(s, "configuration_matches", None).await;
        }
        let change = store::snapshot(s, &plan.before, &plan.desired).await?;
        store::status(s, "applying", None).await?;
        let applied = apply(s, c, &plan).await;
        store::outcome(
            change,
            applied.as_ref().map_or_else(|e| e.code, |()| "submitted"),
        )
        .await?;
        applied?;
        store::persist_web_approval(s, plan.web_approval).await?;
        store::status(s, "submitted", None).await
    }
    .await;
    if let Err(error) = &result {
        store::status(s, "error", Some(error.code)).await?;
    }
    result
}

pub(super) async fn check(node: Option<&str>) -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>().await.map_err(storage)?;
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    for s in store::selected(node).await.map_err(storage)? {
        let _hold = host.lock(SLUG, &s.profile.uuid).await?;
        let c = store::credentials().await?;
        match store::guard(&s, &c.generation).await {
            Err(error) if error.code == "upcloud.paused" => continue,
            other => other?,
        }
        if let Err(error) = reconcile(&s, &c, None).await {
            tracing::warn!(
                node = s.node,
                code = error.code,
                "UpCloud firewall check failed"
            );
        }
    }
    Ok(())
}

pub(super) async fn enqueue(node: Option<String>) -> HostResult<()> {
    if !store::selected(node.as_deref())
        .await
        .map_err(storage)?
        .is_empty()
    {
        laravel::task::spawn(async move {
            if let Err(error) = check(node.as_deref()).await {
                tracing::warn!(code = error.code, "UpCloud firewall check failed");
            }
        });
    }
    Ok(())
}

/// Checks the profile of `node` as it is now, then as it will be once Orbit's table decides on the host with the waiting `allows`
/// in it. Both go by one read of the provider. Nothing is written to it or to the host.
pub(super) async fn ufw_retirement_ready(node: &str, allows: &[i64]) -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>().await.map_err(storage)?;
    for s in store::selected(Some(node)).await.map_err(storage)? {
        let _hold = host.lock(SLUG, &s.profile.uuid).await?;
        let c = store::credentials().await?;
        store::guard(&s, &c.generation).await?;
        let plan = inspect(&s, &c).await?;
        let next = s.profile.enforced();
        let enforced = policy::project(&s.node, &s.profile, s.web_context, allows).await?;
        let scope = enforced.scope(&next, s.approvals.as_ref())?;
        enforced.compile(&next, &plan.inventory, &scope, store::staged(&s).await?)?;
    }
    Ok(())
}

// Called under the same VPN claim as selection. Keep the existing hub active
// until every managed spoke can receive both the old and new source tuples.
pub(super) async fn prepare_vpn(endpoint: Option<&str>, port: u16) -> HostResult<()> {
    let selected = store::selected(None).await.map_err(storage)?;
    if selected.is_empty() {
        return Ok(());
    }
    let next = policy::endpoint(endpoint, port).await?;
    let host = laravel::resolve::<dyn Host>().await.map_err(storage)?;
    let mut ready = true;
    for s in selected {
        let _hold = host.lock(SLUG, &s.profile.uuid).await?;
        let c = store::credentials().await?;
        store::guard(&s, &c.generation).await?;
        let current = policy::observe(&s.node, &s.profile, s.web_context).await?;
        if current.hub != next {
            store::stage(&s, next).await?;
            reconcile(&s, &c, None).await?;
            ready &= store::ready(&s, next).await?;
        }
    }
    if !ready {
        return Err(Refusal::conflict(
            "upcloud.transition",
            "The VPN endpoint is unchanged. Check the staged hub path and retry the VPN update after two minutes.",
        ));
    }
    Ok(())
}
