//! Ordered egress allow lists and their post-commit notification.

use super::{Result, json, sql};

/// The settings whose effective lists may need republishing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Hub,
    Project(i64),
}

/// Reads the Hub list independently of any extension.
pub async fn hub() -> Result<Vec<String>> {
    let row = sql("SELECT egress_allow_domains FROM hub_egress WHERE id = 1")?
        .select_one()
        .await?
        .ok_or_else(|| laravel::Error::msg("missing Hub egress settings"))?;
    json(&row, 0)
}

/// Replaces the list in the caller's transaction. Identical writes need no republish.
pub async fn replace(scope: Scope, domains: &[String]) -> Result<()> {
    let value = serde_json::to_string(domains).expect("a string array serializes");
    let query = match scope {
        Scope::Hub => sql("UPDATE hub_egress SET egress_allow_domains = ?1
                          WHERE id = 1 AND egress_allow_domains <> ?1")?
        .bind(value),
        Scope::Project(id) => sql("UPDATE projects SET egress_allow_domains = ?1
                                  WHERE id = ?2 AND egress_allow_domains <> ?1")?
        .bind(value)
        .bind(id),
    };
    if query.update().await? == 0 {
        return Ok(());
    }
    laravel::db::after_commit(move || async move {
        let state = laravel::container::resolve::<crate::AppState>().await?;
        state.egress_changed.notify_one();
        if let Some(changed) = state.hooks.egress_changed {
            changed(scope).await;
        }
        Ok(())
    })
    .await
}
