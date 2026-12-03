//! Release artifact provenance. GitHub transport supplies authenticated API responses.
use serde_json::{Value, json};

const WORKFLOW: &str = ".github/workflows/ci.yml";
const BRANCH: &str = "main";
const ARCHIVE_LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SelectionError {
    Unavailable,
    Missing { expired: bool },
    InvalidDigest,
    InvalidSize(i64),
}

pub(super) async fn select<F>(
    commit: &str,
    listing: &Value,
    run: impl Fn(u64) -> F,
) -> Result<Value, SelectionError>
where
    F: Future<Output = Result<Value, SelectionError>>,
{
    let artifacts = listing["artifacts"]
        .as_array()
        .filter(|_| listing["total_count"].as_i64().is_some())
        .ok_or(SelectionError::Unavailable)?;
    let name = format!("web-dist-{commit}");
    let mut matching: Vec<_> = artifacts.iter().filter(|row| row["name"] == name).collect();
    matching.sort_by(|left, right| {
        let rank = |row: &Value| {
            (
                row["created_at"].as_str().unwrap_or_default().to_owned(),
                row["id"].as_i64().unwrap_or_default(),
            )
        };
        rank(right).cmp(&rank(left))
    });

    let mut expired = false;
    for artifact in matching {
        if artifact["expired"] != false {
            expired = true;
            continue;
        }
        let candidate = &artifact["workflow_run"];
        let (Some(id), Some(size), Some(run_id), Some(repo)) = (
            artifact["id"].as_u64().filter(|&id| id > 0),
            artifact["size_in_bytes"].as_i64(),
            candidate["id"].as_u64(),
            candidate["repository_id"].as_u64(),
        ) else {
            continue;
        };
        if candidate["head_sha"] != commit
            || candidate["head_branch"] != BRANCH
            || candidate["head_repository_id"] != repo
        {
            continue;
        }
        let run = run(run_id).await?;
        if run["id"] != run_id
            || !matches!(run["event"].as_str(), Some("push" | "workflow_dispatch"))
            || run["head_branch"] != BRANCH
            || run["path"] != WORKFLOW
            || run["head_sha"] != commit
            || run["repository"]["id"] != repo
            || run["head_repository"]["id"] != repo
        {
            continue;
        }
        let digest = artifact["digest"]
            .as_str()
            .map(str::to_ascii_lowercase)
            .filter(|digest| {
                digest.strip_prefix("sha256:").is_some_and(|hex| {
                    hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            })
            .ok_or(SelectionError::InvalidDigest)?;
        if !u64::try_from(size).is_ok_and(|size| (1..=ARCHIVE_LIMIT).contains(&size)) {
            return Err(SelectionError::InvalidSize(size));
        }
        return Ok(json!({"artifact_id": id, "size": size, "digest": digest}));
    }
    Err(SelectionError::Missing { expired })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ignores_untrusted_runs_and_selects_the_latest_accepted_artifact() {
        let commit = "a".repeat(40);
        let digest = format!("sha256:{}", "B".repeat(64));
        let artifact = |id| {
            json!({
                "id": id, "name": format!("web-dist-{commit}"),
                "expired": false, "size_in_bytes": 17, "digest": digest,
                "workflow_run": {
                    "id": id, "head_sha": commit, "head_branch": "main",
                    "repository_id": 41, "head_repository_id": 41,
                }
            })
        };
        let listing =
            json!({"total_count": 3, "artifacts": [artifact(6), artifact(8), artifact(7)]});
        let run = |id| {
            std::future::ready(Ok(json!({
                "id": id, "event": if id == 8 { "pull_request" } else { "workflow_dispatch" },
                "head_branch": "main", "path": WORKFLOW, "head_sha": commit,
                "repository": {"id": 41}, "head_repository": {"id": 41},
            })))
        };
        let selected = select(&commit, &listing, run).await.unwrap();
        assert_eq!(
            selected,
            json!({"artifact_id": 7, "size": 17, "digest": digest.to_ascii_lowercase()})
        );
    }
}
