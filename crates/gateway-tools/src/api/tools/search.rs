//! Hub-only package discovery. Public catalog snapshots are shared across
//! requests. Only the search text ever goes to a registry.
mod cache;
mod catalog;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::LazyLock,
};

use axum::extract::{Query, rejection::QueryRejection};
use futures::future::join_all;
use laravel::container::Inject;
use serde::{Deserialize, Serialize};

use super::{ApiError, ApiResult, AppState, check_node_eligible, data, require_node, tdb};
use crate::db::tool_preferences::{self as prefs, Preferences};
use cache::{Cache, Fetch, Http};
use catalog::{Package, Registry};

static PUBLIC: LazyLock<Cache<Http>> = LazyLock::new(|| Cache::new(Http::new()));

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Search {
    node: String,
    q: String,
    manager: Option<String>,
    limit: Option<usize>,
}

pub(super) async fn search(
    state: Inject<AppState>,
    query: Result<Query<Search>, QueryRejection>,
) -> ApiResult {
    let Query(query) = query.map_err(|_| {
        ApiError::validation("query", "expected node, q and optional manager and limit")
    })?;
    let q = query.q.trim();
    if q.is_empty()
        || q.chars().count() > 128
        || q.chars().any(char::is_control)
        || orbit_redact::redact_credentials(q) != q
    {
        return Err(ApiError::validation(
            "q",
            "expected public search text of 1 to 128 characters",
        ));
    }
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err(ApiError::validation("limit", "expected 1 to 100"));
    }
    let node = require_node(&query.node).await?;
    check_node_eligible(&node)?;
    let supported = prefs::defaults(&node.platform).unwrap_or_default();
    if let Some(manager) = &query.manager
        && (!supported.contains(&manager.as_str()) || Registry::for_manager(manager).is_none())
    {
        return Err(ApiError::validation(
            "manager",
            "manager is not searchable on this platform",
        ));
    }
    let preferences = prefs::get(&node.platform, Some(&node.name)).await?;
    let inventory = state
        .node_states
        .latest(&node.name)
        .map(|state| state.tools)
        .unwrap_or_default();
    let managed = tdb::list(&node.name)
        .await?
        .into_iter()
        .map(|tool| ((tool.manager, tool.package), tool.id))
        .collect();
    let target = Target {
        supported,
        preferences: preferences.preferences,
        inventory,
        managed,
    };
    Ok(data(
        target
            .run(&PUBLIC, q, query.manager.as_deref(), limit)
            .await,
    ))
}

struct Target {
    supported: &'static [&'static str],
    preferences: Preferences,
    inventory: BTreeMap<String, BTreeMap<String, String>>,
    managed: HashMap<(String, String), i64>,
}

#[derive(Serialize)]
struct Results {
    groups: Vec<Group>,
    warnings: Vec<Warning>,
}

#[derive(Serialize)]
struct Warning {
    manager: String,
    message: &'static str,
}

#[derive(Serialize)]
struct Group {
    name: String,
    recommended: Option<Recommendation>,
    options: Vec<Choice>,
}

#[derive(Serialize)]
struct Recommendation {
    manager: String,
    package: String,
}

#[derive(Serialize)]
struct Choice {
    manager: String,
    #[serde(flatten)]
    package: Package,
    active_on_node: bool,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_id: Option<i64>,
    #[serde(skip)]
    relevance: u8,
}

impl Target {
    async fn run(
        &self,
        cache: &Cache<impl Fetch>,
        query: &str,
        filter: Option<&str>,
        limit: usize,
    ) -> Results {
        let mut order = self.supported.to_vec();
        // Stable sort leaves omitted managers in their platform order.
        order.sort_by_key(|name| {
            self.preferences
                .priority
                .iter()
                .position(|m| m == name)
                .unwrap_or(usize::MAX)
        });
        let managers: Vec<_> = order
            .into_iter()
            .filter_map(|manager| {
                let registry = Registry::for_manager(manager)?;
                let active = self.inventory.contains_key(manager);
                if filter.is_some_and(|m| m != manager)
                    || self.preferences.muted.iter().any(|m| m == manager)
                    || (!active && !registry.local())
                {
                    return None;
                }
                Some((manager, registry, active))
            })
            .collect();

        let sources: BTreeSet<_> = managers.iter().map(|(_, registry, _)| *registry).collect();
        let lookups: BTreeMap<_, _> = join_all(
            sources
                .into_iter()
                .map(|source| async move { (source, cache.lookup(source, query).await) }),
        )
        .await
        .into_iter()
        .collect();

        let mut options = vec![];
        let mut warnings = vec![];
        let needle = query.to_lowercase();
        for (manager, registry, active) in managers {
            let lookup = &lookups[&registry];
            if let Some(message) = lookup.warning {
                warnings.push(Warning {
                    manager: manager.into(),
                    message,
                });
            }
            let mut candidates: Vec<_> = lookup
                .packages
                .iter()
                .filter(|p| !registry.local() || p.search_text.contains(&needle))
                .map(|p| (relevance(p, &needle), p))
                .collect();
            candidates.sort_by_key(|(rank, _)| *rank);
            for (relevance, package) in candidates.into_iter().take(100) {
                let tool_id = self
                    .managed
                    .get(&(manager.into(), package.package.clone()))
                    .copied();
                let state = if tool_id.is_some() {
                    "managed"
                } else if self
                    .inventory
                    .get(manager)
                    .is_some_and(|packages| packages.contains_key(&package.package))
                {
                    "unmanaged"
                } else {
                    "available"
                };
                options.push(Choice {
                    manager: manager.into(),
                    package: package.clone(),
                    active_on_node: active,
                    state,
                    tool_id,
                    relevance,
                });
            }
        }
        Results {
            groups: group(options, limit),
            warnings,
        }
    }
}

fn relevance(package: &Package, needle: &str) -> u8 {
    let keys = [package.package.to_lowercase(), package.name.to_lowercase()];
    if keys.iter().any(|k| k == needle) {
        0
    } else if keys.iter().any(|k| k.starts_with(needle)) {
        1
    } else if keys.iter().any(|k| k.contains(needle)) {
        2
    } else {
        3
    }
}

// An option can bridge two earlier groups by matching a name in one and
// a homepage in the other. Resolve all such links before taking the limit.
fn group(options: Vec<Choice>, limit: usize) -> Vec<Group> {
    fn root(parent: &[usize], mut index: usize) -> usize {
        while parent[index] != index {
            index = parent[index];
        }
        index
    }
    let mut parent: Vec<_> = (0..options.len()).collect();
    let mut owners = HashMap::new();
    for (index, choice) in options.iter().enumerate() {
        let p = &choice.package;
        let mut keys = vec![("name", p.name.trim().to_lowercase())];
        if choice.manager != "mas" {
            keys.push(("name", p.package.trim().to_lowercase()));
        }
        if let Some(site) = p.site_key() {
            keys.push(("site", site));
        }
        for key in keys {
            if !key.1.is_empty()
                && let Some(previous) = owners.insert(key, index)
            {
                let a = root(&parent, previous);
                let b = root(&parent, index);
                parent[a.max(b)] = a.min(b);
            }
        }
    }
    let mut grouped = BTreeMap::<usize, Vec<Choice>>::new();
    for (index, option) in options.into_iter().enumerate() {
        grouped
            .entry(root(&parent, index))
            .or_default()
            .push(option);
    }
    let mut groups: Vec<_> = grouped.into_values().collect();
    groups.sort_by_key(|options| options.iter().map(|o| o.relevance).min());
    groups
        .into_iter()
        .take(limit)
        .map(|options| {
            let best = options.iter().find(|o| o.active_on_node);
            let recommended = best.map(|o| Recommendation {
                manager: o.manager.clone(),
                package: o.package.package.clone(),
            });
            let name = best.unwrap_or(&options[0]).package.name.clone();
            Group {
                name,
                recommended,
                options,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
