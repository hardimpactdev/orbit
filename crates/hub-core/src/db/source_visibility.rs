//! What GitHub's webhooks said last of the visibility of a repository.
//!
//! Only `private` counts: then nobody has to ask. That a repository was public proves nothing, as no webhook comes when the App does
//! not get that event, or when the Hub was away. GitHub is asked then, without naming the repository.

use serde_json::Value;

use super::{Result, sql};

/// What a webhook says of one repository.
struct News {
    repository: String,
    public: bool,
    updated_at: String,
}

fn news(body: &[u8]) -> Vec<News> {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return Vec::new();
    };
    let listed = ["repositories", "repositories_added"]
        .iter()
        .filter_map(|key| body.get(key)?.as_array())
        .flatten();
    let text = |repository: &Value, key| Some(repository.get(key)?.as_str()?.to_owned());
    body.get("repository")
        .into_iter()
        .chain(listed)
        .filter_map(|repository| {
            let private = repository.get("private")?.as_bool()?;
            // An internal repository is not private for its organization, but for everybody else.
            let visibility = text(repository, "visibility");
            Some(News {
                repository: text(repository, "full_name")?,
                public: !private && visibility.is_none_or(|visibility| visibility == "public"),
                updated_at: text(repository, "updated_at").unwrap_or_default(),
            })
        })
        .collect()
}

/// Learns from `body`, a webhook whose signature was checked, what it says of each repository in it.
///
/// Deliveries can come late and out of order. A repository gets protected at once, and public only by the latest news.
pub async fn learn(body: &[u8]) -> Result<()> {
    for of in news(body) {
        sql(
            "INSERT INTO github_source_visibility (repository, public, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (repository) DO UPDATE SET
                public = excluded.public,
                updated_at = max(updated_at, excluded.updated_at)
             WHERE excluded.public = 0 OR excluded.updated_at >= updated_at",
        )?
        .bind(of.repository)
        .bind(of.public)
        .bind(of.updated_at)
        .statement()
        .await?;
    }
    Ok(())
}

/// Whether the last news of the repository `owner/name` are that it is not public.
pub async fn is_private(repository: &str) -> Result<bool> {
    let public = sql("SELECT public FROM github_source_visibility WHERE repository = ?1")?
        .bind(repository)
        .scalar::<bool>()
        .await?;
    Ok(public == Some(false))
}
