//! `pki.renew`: the node takes a new intermediate CA under the same Fleet Root CA before its old one runs out.
//!
//! The Gateway sends it on its own, when the stored intermediate has fewer than 90 days left. The agent writes the
//! intermediate into Caddy's storage and has Caddy read it again ([`roles::caddy::renew`]), the same steps a converge
//! runs, and records it in `<state>/pki.json` only once Caddy took it. Nothing else on the node changes. A role whose
//! mark said it was in sync before stays in sync: its mark takes the digest of its steps with the new PKI. A role that
//! drifted keeps its old mark, so the next converge still runs it.

use serde_json::{Value, json};

use super::{
    Context, role,
    roles::{self, Settings, check},
};

/// The roles whose steps include the node's Caddy and so its PKI.
const CADDY_ROLES: [&str; 5] = ["app-dev", "app-prod", "ingress", "websocket", "mail-dev"];

/// Params `{"pki": {root, intermediate, key}}`.
pub fn renew(ctx: &Context, params: &Value) -> Result<Value, String> {
    let pki = role::parse_pki(params)?.ok_or("params.pki is required")?;
    apply(ctx, pki, false)
}

pub fn prepare(ctx: &Context, params: &Value) -> Result<Value, String> {
    let pki = role::parse_pki(params)?.ok_or("params.pki is required")?;
    apply(ctx, pki, true)
}

fn apply(ctx: &Context, pki: orbit_proto::pki::NodePki, prepare: bool) -> Result<Value, String> {
    let _lock = role::lock(&ctx.roles)?;
    let before = ctx.roles.effective();
    let installed = role::installed_roles(&before.role_marks());
    let serving_role = installed.iter().any(|r| CADDY_ROLES.contains(&r.as_str()));
    if !prepare
        && !serving_role
        && !std::path::Path::new(&roles::caddy::base_config(&before)).exists()
    {
        return Err("pki.no_caddy: no role on this node runs Caddy".into());
    }
    let in_sync = in_sync_roles(&before, &installed);
    let mut after = before.clone();
    after.pki = Some(pki);
    let steps = if prepare && !serving_role {
        roles::caddy::install(&after)
    } else {
        roles::caddy::renew(&after).ok_or("the settings hold no PKI")?
    };
    let report = roles::run(&steps)?;
    let after = after.with_pki(after.pki.clone())?;
    for r in &in_sync {
        role::record_applied(&after, r, &check::plan_digest(&roles::install(r, &after)))?;
    }
    Ok(json!({
        "steps": report,
        "pki": after.pki.as_ref().map(orbit_proto::pki::NodePki::digest),
        "in_sync": in_sync,
    }))
}

/// The roles of `installed` whose mark holds the digest of their current steps under `s`.
fn in_sync_roles(s: &Settings, installed: &[String]) -> Vec<String> {
    installed
        .iter()
        .filter(|r| {
            role::applied(s, r).is_some_and(|d| d == check::plan_digest(&roles::install(r, s)))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pki(intermediate: &str) -> orbit_proto::pki::NodePki {
        orbit_proto::pki::NodePki {
            root: "ROOT PEM".into(),
            intermediate: intermediate.into(),
            key: zeroize::Zeroizing::new("THE KEY".into()),
        }
    }

    #[test]
    fn a_role_in_sync_before_the_renewal_is_the_one_whose_mark_moves() {
        let mut s = roles::tests::settings("renew");
        s.state = std::env::temp_dir()
            .join(format!("orbit-pki-renew-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let _ = std::fs::remove_dir_all(&s.state);
        std::fs::create_dir_all(s.role_marks()).unwrap();
        s.pki = Some(pki("OLD"));
        let digest = |r: &str, s: &Settings| check::plan_digest(&roles::install(r, s));
        role::record_applied(&s, "app-dev", &digest("app-dev", &s)).unwrap();
        role::record_applied(&s, "ingress", "drifted").unwrap();
        let installed = role::installed_roles(&s.role_marks());
        assert_eq!(in_sync_roles(&s, &installed), ["app-dev"]);

        // The new intermediate changes the role's steps: without a new mark the role would drift.
        let mut after = s.clone();
        after.pki = Some(pki("NEW"));
        assert_ne!(digest("app-dev", &after), digest("app-dev", &s));
        role::record_applied(&after, "app-dev", &digest("app-dev", &after)).unwrap();
        assert_eq!(in_sync_roles(&after, &installed), ["app-dev"]);
        std::fs::remove_dir_all(&s.state).unwrap();
    }
}
