//! Check that ending a task copy preserves its latest approved work.

use laravel::axum::http::StatusCode;
use serde_json::{Value, json};

use crate::activity_http::{self, Answer, NodeRow, error, gateway_db};

use super::project_merge::{API, ReadRepository, app_client, github_response, repository, send};

#[derive(laravel::db::FromRow)]
struct Review {
    approved: Option<String>,
    repository_url: Option<String>,
    pr_branch: Option<String>,
    pr_url: Option<String>,
    has_workspace: bool,
    copy: Option<i64>,
}

pub(super) async fn check(caller: i64, group: i64) -> laravel::Result<Answer> {
    let store = gateway_db()?;
    let Some(node) = store
        .query("select id,name from nodes where id=? and status='active'")
        .bind(caller)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "The caller is not an active WireGuard peer.",
            json!([]),
        ));
    };
    if let Some(refusal) = activity_http::gateway_access(&node).await? {
        return Ok(refusal);
    }
    assert_on_origin(group).await
}

/// The lifecycle admission calls this while it owns the task execution lock.
pub(crate) async fn assert_on_origin(group: i64) -> laravel::Result<Answer> {
    let store = gateway_db()?;
    let Some(review) = store.query(
        r"select p.repository_url,t.pr_branch,t.pr_url,
             case when coalesce(t.pr_branch,'')<>'' or
                (p.review_and_merge and trim(coalesce(p.merge_check,''), char(32,9,10,13,11,0))<>''
                 and p.source_access='github_app')
             then (select sha from task_reviewed_commits where task_id=t.id order by id desc limit 1)
             else (select commit_sha from task_comments where task_group_id=t.id and type='approved'
                   and commit_sha is not null order by id desc limit 1) end as approved,
             exists(select 1 from instances where task_workspace_owner_id=t.id) as has_workspace,
             (select i.id from instances i join instance_runtimes r on r.instance_id=i.id and r.node_id=i.node_id
              where i.task_workspace_owner_id=t.id and i.project_id=t.project_id
              and t.taskable_type in ('instance','App\Models\Instance') and t.taskable_id=i.id) as copy
         from tasks t join projects p on p.id=t.project_id where t.id=? and t.parent_id is null",
    ).bind(group).select_one_as::<Review>().await? else {
        return Ok(error(StatusCode::NOT_FOUND, "http.404", "Resource not found.", json!([])));
    };
    let Some(approved) = review
        .approved
        .as_deref()
        .filter(|value| !value.is_empty() && review.has_workspace)
    else {
        return Ok(allowed());
    };
    let default_branch = format!("task-{group}");
    let branch = review
        .pr_branch
        .as_deref()
        .filter(|branch| !branch.is_empty())
        .unwrap_or(&default_branch);
    if !crate::families::conn_tasks::task_sync_admission::valid_branch(branch) {
        return Ok(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "gateway.unhandled",
            "The gateway could not complete the request.",
            json!([]),
        ));
    }
    let origin = repository(review.repository_url.as_deref().unwrap_or_default())?;
    let on_origin = if let Some(origin) = origin
        && let Ok(Some((client, jwt))) = app_client().await
        && let Some(repo) = ReadRepository::open(&client, API, &jwt, &origin).await
    {
        reaches(
            &client,
            &repo,
            approved,
            branch,
            pull_number(&origin, review.pr_url.as_deref()),
        )
        .await
    } else {
        false
    };
    decide(approved, branch, on_origin, async {
        let Some(copy) = review.copy else {
            return Ok(false);
        };
        let latest = store.query(
            "select input, json_extract(result,'$.work') from operations
             where kind='tasks.sync' and target_type='task_group' and target_id=? and status='succeeded'
             order by id desc limit 1",
        ).bind(group).select_one_as::<(String,Option<String>)>().await?;
        let Some(head) = latest.and_then(|(input, work)| carried_head(&input, work.as_deref(), approved)) else {
            return Ok(false);
        };
        let workspace = crate::families::instance::workspace_read::read(copy, &[]).await?;
        Ok(workspace["head_commit"].as_str() == Some(head.as_str()))
    }).await
}

async fn decide(
    approved: &str,
    branch: &str,
    on_origin: bool,
    carried: impl Future<Output = laravel::Result<bool>>,
) -> laravel::Result<Answer> {
    Ok(if on_origin || carried.await? {
        allowed()
    } else {
        unpublished(approved, branch)
    })
}

fn allowed() -> Answer {
    (StatusCode::OK, json!({}), None)
}

fn unpublished(approved: &str, branch: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "tasks.approved_work_unpublished",
        &format!(
            "Approved commit {approved} is not on origin's {branch} branch. Run task:publish first."
        ),
        json!({"commit":approved,"branch":branch}),
    )
}

fn pull_number(origin: &str, pr_url: Option<&str>) -> Option<u64> {
    let path = pr_url?.strip_prefix("https://github.com/")?;
    let (repo, number) = path.rsplit_once("/pull/")?;
    if !repo.eq_ignore_ascii_case(origin)
        || number.starts_with('0')
        || number.is_empty()
        || number.len() > 10
        || !number.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    number.parse().ok()
}

fn sha(value: &Value) -> Option<&str> {
    value.as_str().filter(|sha| {
        sha.len() == 40
            && sha
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn carried_head(input: &str, work: Option<&str>, approved: &str) -> Option<String> {
    let input: Value = serde_json::from_str(input).ok()?;
    let work: Value = serde_json::from_str(work?).ok()?;
    if input["copy"]["approved"] != approved
        || work["approved_held"] != true
        || work["paths"]["count"].as_i64() != Some(0)
        || !work["empty"].is_boolean()
    {
        return None;
    }
    work["head"].as_str().map(str::to_owned)
}

async fn reaches(
    client: &reqwest::Client,
    repo: &ReadRepository<'_>,
    approved: &str,
    branch: &str,
    number: Option<u64>,
) -> bool {
    origin_head(client, repo, approved, branch, number)
        .await
        .unwrap_or(false)
}

async fn origin_head(
    client: &reqwest::Client,
    repo: &ReadRepository<'_>,
    approved: &str,
    branch: &str,
    number: Option<u64>,
) -> Option<bool> {
    let contents = repo.grant("contents").await?;
    let mut branch_ref = reqwest::Url::parse(&format!("{}/git/ref/heads", repo.base)).ok()?;
    branch_ref
        .path_segments_mut()
        .ok()?
        .extend(branch.split('/'));
    let response = github_response(client.get(branch_ref), &contents).await?;
    let head = if response.status() == StatusCode::NOT_FOUND {
        let number = number?;
        let grant = repo.grant("pull_requests").await?;
        let pull = send(client.get(format!("{}/pulls/{number}", repo.base)), &grant).await?;
        if pull["merged"] != true {
            return Some(false);
        }
        let head = pull["head"]["sha"].as_str()?;
        if head.is_empty() {
            return Some(false);
        }
        head.to_owned()
    } else {
        if !response.status().is_success() {
            return None;
        }
        let reference: Value = response.json().await.ok()?;
        if reference["ref"] != format!("refs/heads/{branch}")
            || reference["object"]["type"] != "commit"
        {
            return Some(false);
        }
        sha(&reference["object"]["sha"])?.to_owned()
    };
    let mut compare = reqwest::Url::parse(&format!("{}/compare", repo.base)).ok()?;
    compare
        .path_segments_mut()
        .ok()?
        .push(&format!("{approved}...{head}"));
    let comparison = send(client.get(compare).query(&[("per_page", 1)]), &contents).await?;
    let base = sha(&comparison["base_commit"]["sha"])?;
    let merge_base = sha(&comparison["merge_base_commit"]["sha"])?;
    let status = comparison["status"].as_str()?;
    Some(base == approved && (status == "identical" || (status == "ahead" && merge_base == base)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::axum::{
        Json, Router,
        http::HeaderMap,
        response::IntoResponse,
        routing::{get, post},
    };

    const APPROVED: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn only_a_sync_for_the_same_approved_commit_can_supply_content_evidence() {
        let input = json!({"copy":{"approved":APPROVED}}).to_string();
        let mut work = json!({"head":HEAD,"empty":true,"approved_held":true,"paths":{"count":0}});
        assert_eq!(
            carried_head(&input, Some(&work.to_string()), APPROVED).as_deref(),
            Some(HEAD)
        );
        assert_eq!(carried_head(&input, Some(&work.to_string()), HEAD), None);
        work["paths"]["count"] = json!(1);
        assert_eq!(
            carried_head(&input, Some(&work.to_string()), APPROVED),
            None
        );
        work["paths"]["count"] = json!(0);
        work["approved_held"] = json!(false);
        assert_eq!(
            carried_head(&input, Some(&work.to_string()), APPROVED),
            None
        );
        work["approved_held"] = json!(true);
        work["empty"] = Value::Null;
        assert_eq!(
            carried_head(&input, Some(&work.to_string()), APPROVED),
            None
        );
    }

    #[tokio::test]
    async fn applies_php_decisions_for_ancestry_merged_pr_content_and_unreadable_github() {
        let router = Router::new()
            .route("/repos/Orbit/Project/installation", get(|| async { Json(json!({"id":4})) }))
            .route("/app/installations/4/access_tokens", post(|Json(body): Json<Value>| async move {
                assert_eq!(body["repositories"], json!(["Project"]));
                let permissions = body["permissions"].as_object().unwrap();
                assert_eq!(permissions.len(), 1);
                let (permission, level) = permissions.iter().next().unwrap();
                assert!(matches!(permission.as_str(), "contents" | "pull_requests"));
                assert_eq!(level, "read");
                Json(json!({
                    "token": format!("fixture-{permission}"),
                    "permissions":permissions,
                    "expires_at": jiff::Timestamp::from_second(
                        jiff::Timestamp::now().as_second() + 1800
                    ).unwrap().to_string()
                }))
            }))
            .route("/repos/Orbit/Project/git/ref/heads/{*branch}", get(
                |laravel::axum::extract::Path(branch): laravel::axum::extract::Path<String>, headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer fixture-contents");
                    match branch.as_str() {
                        "merged" => StatusCode::NOT_FOUND.into_response(),
                        "unreadable" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        _ => Json(json!({
                            "ref":format!("refs/heads/{branch}"),
                            "object":{"type":"commit","sha":if branch == "refused" { APPROVED } else { HEAD }}
                        })).into_response(),
                    }
                }
            ))
            .route("/repos/Orbit/Project/pulls/3", get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer fixture-pull_requests");
                Json(json!({"merged":true,"head":{"sha":HEAD}}))
            }))
            .route("/repos/Orbit/Project/compare/{comparison}", get(
                |laravel::axum::extract::Path(comparison): laravel::axum::extract::Path<String>, headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer fixture-contents");
                    assert!(comparison.starts_with(&format!("{APPROVED}...")));
                    Json(json!({
                        "status": if comparison.ends_with(HEAD) { "ahead" } else { "diverged" },
                        "base_commit":{"sha":APPROVED},"merge_base_commit":{"sha":APPROVED}
                    }))
                }
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server =
            tokio::spawn(async move { laravel::axum::serve(listener, router).await.unwrap() });
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let repo = ReadRepository::open(&client, &base, "fixture-app", "Orbit/Project")
            .await
            .unwrap();

        for branch in ["feature/topic", "merged"] {
            let on_origin = reaches(&client, &repo, APPROVED, branch, Some(3)).await;
            let response = decide(APPROVED, branch, on_origin, async {
                panic!("unexpected content read")
            })
            .await
            .unwrap();
            assert_eq!(response.0, StatusCode::OK);
        }
        let input = json!({"copy":{"approved":APPROVED}}).to_string();
        let work =
            json!({"head":HEAD,"empty":false,"approved_held":true,"paths":{"count":0}}).to_string();
        let carried = carried_head(&input, Some(&work), APPROVED);
        let on_origin = reaches(&client, &repo, APPROVED, "refused", None).await;
        assert!(!on_origin);
        let response = decide(APPROVED, "refused", on_origin, async {
            Ok(carried.as_deref() == Some(HEAD))
        })
        .await
        .unwrap();
        assert_eq!(response.0, StatusCode::OK);
        for branch in ["refused", "unreadable"] {
            let on_origin = reaches(&client, &repo, APPROVED, branch, Some(3)).await;
            let response = decide(APPROVED, branch, on_origin, async {
                Ok(carried.as_deref() == Some(APPROVED))
            })
            .await
            .unwrap();
            assert_eq!(response.0, StatusCode::CONFLICT);
            assert_eq!(
                response.1,
                json!({"error":{
                    "code":"tasks.approved_work_unpublished",
                    "message":format!("Approved commit {APPROVED} is not on origin's {branch} branch. Run task:publish first."),
                    "details":{"commit":APPROVED,"branch":branch}
                }})
            );
        }
        server.abort();
    }
}
