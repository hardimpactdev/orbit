//! The node's Routes, served by its Caddy through the admin socket ([`crate::caddy`]).
//!
//! `route.caddy_converge` `{"sites": [...], "keep": [...]}`: the node serves exactly these sites, and the sites in
//! `keep` (Routes another running Operation changes) as it serves them now. A Route whose only change is its target is
//! one `PATCH /id/route-<id>`; a new or removed Route, domain or publication is one `POST /load`, as it also changes the
//! TLS names. Either keeps each sleeping Instance's swapped upstream and each production Instance's live release.
//!
//! A production Instance's site (`release`, the Instance's id) proxies to the Instance's live release, which its
//! release switch sets; before the first release it answers 503.
//!
//! A development Instance's site may carry a wake handler (`wake`): while the Instance's asleep marker exists, a visit
//! first goes to the Gateway's activation endpoint (`forward_auth`), which wakes the Instance and answers once it runs;
//! then the proxy serves the visit. Every other visit is written to the Instance's access log, which dates its last
//! visit.

use serde::Deserialize;
use serde_json::{Value, json};

use super::Context;
use crate::caddy::{self, Applied, Site};

/// The folder of the production Instances' release files on the node.
pub fn production(s: &super::roles::Settings) -> String {
    format!("{}/production", s.lib())
}

#[derive(Deserialize)]
struct Converge {
    sites: Vec<Site>,
    #[serde(default)]
    keep: Vec<i64>,
}

fn params<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, String> {
    T::deserialize(params).map_err(|e| format!("route.input_invalid: params: {e}"))
}

fn answer(applied: Applied, sites: &[i64]) -> Value {
    json!({"applied": applied, "sites": sites})
}

pub fn converge(ctx: &Context, p: &Value) -> Result<Value, String> {
    let Converge { sites, keep } = params(p)?;
    let ids: Vec<i64> = sites.iter().map(|s| s.id).collect();
    let applied = caddy::block_on(caddy::node(&ctx.roles).reconcile(sites, &keep))??;
    Ok(answer(applied, &ids))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_are_typed() {
        let ok = json!({"sites": [{"id": 1, "domain": "a.orbit", "publication": "private",
            "upstream": "http://127.0.0.1:1"}]});
        assert_eq!(params::<Converge>(&ok).unwrap().sites[0].domain, "a.orbit");
        assert!(params::<Converge>(&json!({})).is_err());
        assert!(params::<Converge>(&json!({"sites": [{"id": 1}]})).is_err());
        assert_eq!(
            params::<Converge>(&json!({"sites": [], "keep": [4]}))
                .unwrap()
                .keep,
            vec![4]
        );
    }
}
