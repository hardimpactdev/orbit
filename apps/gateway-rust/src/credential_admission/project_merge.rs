//! Repository-scoped PR evidence on the key-holding worker.
//! The public listener receives only repository, head and base names.
use std::time::Duration;

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use laravel::{axum::http::StatusCode, crypt::Encrypter};
use serde_json::{Value, json};

use crate::activity_http::{Answer, error, gateway_db};

pub(crate) const API: &str = "https://api.github.com";

#[derive(laravel::db::FromRow)]
struct Project {
    repository_url: Option<String>,
    default_branch: Option<String>,
    merge_check: Option<String>,
    source_access: String,
    review_and_merge: bool,
}

#[derive(laravel::db::FromRow)]
struct Setting {
    key: String,
    value: String,
    is_secret: bool,
}

pub(super) async fn evidence(
    caller: i64,
    project: i64,
    number: i64,
    head: String,
) -> laravel::Result<Answer> {
    if project <= 0
        || number <= 0
        || head.len() != 40
        || !head
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({}),
        ));
    }
    let db = gateway_db()?;
    let Some(node) = db
        .query("select id, name from nodes where id = ? and status = 'active'")
        .bind(caller)
        .select_one_as::<crate::activity_http::NodeRow>()
        .await?
    else {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
            json!({}),
        ));
    };
    if let Some(refusal) = crate::activity_http::gateway_access(&node).await? {
        return Ok(refusal);
    }
    let Some(project) = db
        .query(
            "select repository_url, default_branch, merge_check, source_access, review_and_merge
        from projects where id = ?",
        )
        .bind(project)
        .select_one_as::<Project>()
        .await?
    else {
        return Ok(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        ));
    };
    let Some(check) = project
        .merge_check
        .as_deref()
        .map(str::trim)
        .filter(|check| {
            !check.is_empty() && project.review_and_merge && project.source_access == "github_app"
        })
    else {
        return Ok(conflict(
            "project.review_and_merge_disabled",
            "This Project does not take part in review and merge.",
        ));
    };
    let Some(origin) = project.repository_url.as_deref() else {
        return Ok(conflict(
            "project.repository_required",
            "This Project has no repository.",
        ));
    };
    let Some(repository) = repository(origin)? else {
        return Ok(conflict(
            "tasks_pr.no_pull_request",
            "The Project needs a GitHub repository.",
        ));
    };
    let Some((client, jwt)) = app_client().await? else {
        return Ok(unreadable());
    };
    Ok(observe(
        &client,
        API,
        &jwt,
        &repository,
        number,
        &head,
        check,
        project.default_branch.as_deref(),
    )
    .await)
}

pub(crate) async fn app_client() -> laravel::Result<Option<(reqwest::Client, String)>> {
    let db = gateway_db()?;
    let settings = db.query("select key, value, is_secret from settings where scope_type = 'gateway' and scope_id = 0
        and key in ('github.app', 'github.app.private_key')").select_as::<Setting>().await?;
    let encrypter = Encrypter::from_config(&laravel::config::config().app)?;
    let value = |key| -> Option<String> {
        let setting = settings.iter().find(|setting| setting.key == key)?;
        if setting.is_secret {
            encrypter.decrypt_string(&setting.value).ok()
        } else if key == "github.app" {
            Some(setting.value.clone())
        } else {
            None
        }
    };
    let app = value("github.app").and_then(|value| serde_json::from_str::<Value>(&value).ok());
    let Some(app_id) = app
        .as_ref()
        .and_then(|app| app["app_id"].as_i64())
        .filter(|id| *id > 0)
    else {
        return Ok(None);
    };
    let Some(jwt) = value("github.app.private_key").and_then(|pem| app_jwt(app_id, &pem)) else {
        return Ok(None);
    };
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("orbit-gateway")
        .build()?;
    Ok(Some((client, jwt)))
}

pub(crate) fn repository(origin: &str) -> laravel::Result<Option<String>> {
    let pattern = pcre2::bytes::Regex::new(
        r"\A(?:https://github\.com/|ssh://git@github\.com/|git@github\.com:)([A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?)/([A-Za-z0-9._-]{1,100}?)(?:\.git)?/?\z",
    )?;
    let Some(captures) = pattern.captures(origin.as_bytes())? else {
        return Ok(None);
    };
    let owner = captures
        .get(1)
        .map(|capture| capture.as_bytes())
        .unwrap_or_default();
    let name = captures
        .get(2)
        .map(|capture| capture.as_bytes())
        .unwrap_or_default();
    if matches!(name, b"." | b"..") {
        return Ok(None);
    }
    Ok(Some(format!(
        "{}/{}",
        std::str::from_utf8(owner)?,
        std::str::from_utf8(name)?
    )))
}

pub(crate) fn app_jwt(id: i64, pem: &str) -> Option<String> {
    use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
    let (begin, end, pkcs8) = if pem.starts_with("-----BEGIN RSA PRIVATE KEY-----") {
        (
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----END RSA PRIVATE KEY-----",
            false,
        )
    } else {
        (
            "-----BEGIN PRIVATE KEY-----",
            "-----END PRIVATE KEY-----",
            true,
        )
    };
    let body = pem.trim().strip_prefix(begin)?.strip_suffix(end)?;
    let der = STANDARD
        .decode(
            body.chars()
                .filter(|ch| !ch.is_ascii_whitespace())
                .collect::<String>(),
        )
        .ok()?;
    let key = if pkcs8 {
        RsaKeyPair::from_pkcs8(&der)
    } else {
        RsaKeyPair::from_der(&der)
    }
    .ok()?;
    let now = crate::engine::now_ms() / 1000;
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#),
        URL_SAFE_NO_PAD
            .encode(json!({"iat": now - 60, "exp": now + 540, "iss": id.to_string()}).to_string())
    );
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(
        &RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        input.as_bytes(),
        &mut signature,
    )
    .ok()?;
    Some(format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

#[allow(
    clippy::too_many_arguments,
    reason = "The evidence is bound to the exact requested repository, number, head and check"
)]
async fn observe(
    client: &reqwest::Client,
    api: &str,
    jwt: &str,
    repository: &str,
    number: i64,
    head: &str,
    check: &str,
    default_branch: Option<&str>,
) -> Answer {
    let Some(repo) = ReadRepository::open(client, api, jwt, repository).await else {
        return unreadable();
    };
    let base = &repo.base;
    let Some(token) = repo.grant("pull_requests").await else {
        return unreadable();
    };
    let Some(pull) = send(client.get(format!("{base}/pulls/{number}")), &token).await else {
        return unreadable();
    };
    if pull["merged"] == true || pull["state"] == "closed" {
        return conflict("tasks_pr.no_pull_request", "The pull request is not open.");
    }
    if pull["head"]["sha"].as_str() != Some(head) {
        return conflict(
            "tasks_pr.head_moved",
            "The pull request head is not the admitted head.",
        );
    }
    let Some(check_token) = repo.grant("checks").await else {
        return check_refusal("unreadable");
    };
    let mut runs = Vec::new();
    let mut total = None;
    let mut count = 0;
    for page in 1..=10 {
        let request = client
            .get(format!("{base}/commits/{head}/check-runs"))
            .query(&[
                ("per_page", "100"),
                ("page", &page.to_string()),
                ("check_name", check),
            ]);
        let Some(reply) = send(request, &check_token).await else {
            return unreadable();
        };
        let Some(expected) = reply["total_count"].as_u64() else {
            return unreadable();
        };
        let Some(rows) = reply["check_runs"].as_array() else {
            return unreadable();
        };
        if total.is_some_and(|total| total != expected) {
            return unreadable();
        }
        total = Some(expected);
        count += rows.len() as u64;
        if count > expected || (count < expected && rows.is_empty()) {
            return unreadable();
        }
        runs.extend(
            rows.iter()
                .filter(|row| row["name"].as_str() == Some(check))
                .cloned(),
        );
        if count == expected {
            break;
        }
    }
    if total != Some(count) {
        return unreadable();
    }
    let state = check_state(&runs, head);
    if state != "passed" {
        return check_refusal(state);
    }
    if pull["draft"] == true {
        return conflict("tasks_pr.draft", "The pull request is still a draft.");
    }
    let base_ref = pull["base"]["ref"]
        .as_str()
        .filter(|value| !value.is_empty());
    if base_ref != default_branch {
        return conflict(
            "tasks_pr.wrong_base",
            "The pull request does not target the default branch of the Project.",
        );
    }
    if !pull["head"]["repo"]["full_name"].is_string()
        || pull["head"]["repo"]["full_name"] != pull["base"]["repo"]["full_name"]
    {
        return conflict(
            "tasks_pr.from_fork",
            "A pull request from a fork is not merged here: its own workflow can report the merge check.",
        );
    }
    (
        StatusCode::OK,
        json!({"repository": repository, "head_ref": pull["head"]["ref"].as_str(), "base_ref": base_ref, "check": check}),
        None,
    )
}

pub(crate) struct ReadRepository<'a> {
    client: &'a reqwest::Client,
    api: &'a str,
    jwt: &'a str,
    name: &'a str,
    installation: i64,
    pub(crate) base: String,
}

impl<'a> ReadRepository<'a> {
    pub(crate) async fn open(
        client: &'a reqwest::Client,
        api: &'a str,
        jwt: &'a str,
        repository: &'a str,
    ) -> Option<Self> {
        let (_, name) = repository.split_once('/')?;
        let base = format!("{api}/repos/{repository}");
        let installation = send(client.get(format!("{base}/installation")), jwt).await?["id"]
            .as_i64()
            .filter(|id| *id > 0)?;
        Some(Self {
            client,
            api,
            jwt,
            name,
            installation,
            base,
        })
    }

    pub(crate) async fn grant(&self, permission: &str) -> Option<String> {
        let reply = send(
            self.client
                .post(format!(
                    "{}/app/installations/{}/access_tokens",
                    self.api, self.installation
                ))
                .json(&json!({"repositories":[self.name], "permissions":{permission:"read"}})),
            self.jwt,
        )
        .await?;
        read_token(&reply, permission)
    }

    pub(crate) async fn grant_write(&self, permission: &str) -> Option<String> {
        let reply = send(
            self.client
                .post(format!(
                    "{}/app/installations/{}/access_tokens",
                    self.api, self.installation
                ))
                .json(&json!({"repositories":[self.name], "permissions":{permission:"write"}})),
            self.jwt,
        )
        .await?;
        let expires: jiff::Timestamp = reply["expires_at"].as_str()?.parse().ok()?;
        let lifetime = expires.as_second() - jiff::Timestamp::now().as_second();
        let grants = reply["permissions"].as_object()?;
        if !(1..=3600).contains(&lifetime)
            || reply["permissions"][permission] != "write"
            || grants.iter().any(|(name, level)| {
                (name != permission && name != "metadata")
                    || (name == "metadata" && level != "read")
            })
        {
            return None;
        }
        reply["token"]
            .as_str()
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
    }
}

pub(crate) async fn github_response(
    request: reqwest::RequestBuilder,
    token: &str,
) -> Option<reqwest::Response> {
    request
        .bearer_auth(token)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .ok()
}

pub(crate) async fn send(request: reqwest::RequestBuilder, token: &str) -> Option<Value> {
    let response = github_response(request, token).await?;
    if !response.status().is_success() {
        return None;
    }
    response.json().await.ok()
}

fn read_token(reply: &Value, permission: &str) -> Option<String> {
    let expires: jiff::Timestamp = reply["expires_at"].as_str()?.parse().ok()?;
    let lifetime = expires.as_second() - jiff::Timestamp::now().as_second();
    let grants = reply["permissions"].as_object()?;
    if !(1..=3600).contains(&lifetime)
        || reply["permissions"][permission] != "read"
        || grants
            .iter()
            .any(|(name, level)| (name != permission && name != "metadata") || level != "read")
    {
        return None;
    }
    reply["token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

pub(crate) fn check_state(rows: &[Value], head: &str) -> &'static str {
    if rows.is_empty() {
        "missing"
    } else if rows
        .iter()
        .any(|row| row["app"]["slug"] != "github-actions" || row["head_sha"] != head)
    {
        "failed"
    } else if rows.iter().any(|row| row["status"] != "completed") {
        "pending"
    } else if rows.iter().any(|row| row["conclusion"] != "success") {
        "failed"
    } else {
        "passed"
    }
}

fn conflict(code: &'static str, detail: &str) -> Answer {
    error(StatusCode::CONFLICT, code, detail, json!({}))
}

fn check_refusal(state: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "tasks_pr.checks_not_passed",
        "The Project merge check did not pass on this head.",
        json!({"state": state}),
    )
}

fn unreadable() -> Answer {
    error(
        StatusCode::BAD_GATEWAY,
        "tasks_pr.github_unreadable",
        "The Gateway could not read the pull request from GitHub.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_check_rejects_another_app_or_head_before_considering_pending() {
        let pass = json!({"app":{"slug":"github-actions"},"head_sha":"expected","status":"completed","conclusion":"success"});
        let mut pending = pass.clone();
        pending["status"] = json!("in_progress");
        let mut other = pass.clone();
        other["head_sha"] = json!("other");
        assert_eq!(check_state(&[], "expected"), "missing");
        assert_eq!(
            check_state(std::slice::from_ref(&pass), "expected"),
            "passed"
        );
        assert_eq!(check_state(&[pass, pending.clone()], "expected"), "pending");
        assert_eq!(check_state(&[pending, other], "expected"), "failed");
        assert!(
            repository("git@github.com:Orbit/Project.git")
                .unwrap()
                .as_deref()
                == Some("Orbit/Project")
        );
        assert!(
            repository("https://github.com.evil/Orbit/Project")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn read_grant_requires_short_expiry_and_only_requested_access() {
        let now = jiff::Timestamp::now().as_second();
        let expiry = |seconds| {
            jiff::Timestamp::from_second(now + seconds)
                .unwrap()
                .to_string()
        };
        let mut reply = json!({
            "token": "fixture",
            "permissions": {"checks": "read", "metadata": "read"},
            "expires_at": expiry(1800),
        });
        assert!(read_token(&reply, "checks").is_some());
        assert!(read_token(&reply, "pull_requests").is_none());
        reply["permissions"]["contents"] = json!("write");
        assert!(read_token(&reply, "checks").is_none());
        reply["permissions"] = json!({"checks": "read"});
        for seconds in [-1, 7200] {
            reply["expires_at"] = json!(expiry(seconds));
            assert!(read_token(&reply, "checks").is_none());
        }
    }

    #[tokio::test]
    async fn forge_evidence_uses_separate_read_grants_and_returns_only_public_facts() {
        use laravel::axum::{
            Json, Router,
            http::HeaderMap,
            routing::{get, post},
        };

        let app = Router::new()
            .route("/repos/Orbit/Project/installation", get(|headers: HeaderMap| async move {
                assert!(headers.get("authorization").is_some_and(|header| header == "Bearer fixture-app"));
                Json(json!({"id": 4}))
            }))
            .route("/app/installations/4/access_tokens", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert!(headers.get("authorization").is_some_and(|header| header == "Bearer fixture-app"));
                assert_eq!(body["repositories"], json!(["Project"]));
                let permissions = body["permissions"].as_object().unwrap();
                assert_eq!(permissions.len(), 1);
                let grant = permissions.iter().next().unwrap();
                assert_eq!(grant.1, "read");
                let issued = match grant.0.as_str() {
                    "pull_requests" => "fixture-pull-read",
                    "checks" => "fixture-check-read",
                    _ => panic!("unexpected grant"),
                };
                Json(json!({
                    "token": issued,
                    "permissions": permissions,
                    "expires_at": jiff::Timestamp::from_second(
                        jiff::Timestamp::now().as_second() + 1800
                    ).unwrap().to_string()
                }))
            }))
            .route("/repos/Orbit/Project/pulls/3", get(|headers: HeaderMap| async move {
                assert!(headers.get("authorization").is_some_and(|header| header == "Bearer fixture-pull-read"));
                Json(json!({"state": "open", "draft": false, "body": "private fixture description",
                    "head": {"sha":"expected","ref":"feature","repo":{"full_name":"Orbit/Project"}},
                    "base": {"ref":"main","repo":{"full_name":"Orbit/Project"}}}))
            }))
            .route("/repos/Orbit/Project/commits/expected/check-runs", get(|headers: HeaderMap| async move {
                assert!(headers.get("authorization").is_some_and(|header| header == "Bearer fixture-check-read"));
                Json(json!({"total_count":1,"check_runs":[{"name":"merge-check","app":{"slug":"github-actions"},
                    "head_sha":"expected","status":"completed","conclusion":"success","output":{"summary":"private check"}}]}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server =
            tokio::spawn(async move { laravel::axum::serve(listener, app).await.unwrap() });
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (status, evidence, _) = observe(
            &reqwest::Client::builder().no_proxy().build().unwrap(),
            &base,
            "fixture-app",
            "Orbit/Project",
            3,
            "expected",
            "merge-check",
            Some("main"),
        )
        .await;
        server.abort();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            evidence,
            json!({"repository":"Orbit/Project","head_ref":"feature","base_ref":"main","check":"merge-check"})
        );
    }
}
