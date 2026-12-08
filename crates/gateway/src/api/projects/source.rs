//! `project:source` (`POST /projects/{project}/source`): starts `project.detect`, which reads the Project's source on an
//! app-dev node (`project.source`) and classifies it ([`super::detect`]): its branch head, the PHP version its Instances
//! run, whether it is a Laravel application, the rule its source breaks, and the type the source looks like. Orbit read
//! these facts at Project create and default deploy (`CaptureProjectSourceFactsAction`); Omega answers them in the
//! Operation's result and stores nothing.

use crate::operations::JobError;

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    response::Response,
};
use laravel::container::Inject;
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Value, json};

use super::detect;
use super::find_project;
use super::rules::{Errors, ProjectType};
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
    db::{self, projects as pdb},
    operations::{self, JobResult, db_err, require_online, send_action},
};

/// The Operation kind.
pub const DETECT: &str = "project.detect";

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.post("project:source", "/projects/{project}/source", start);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    node: Option<Value>,
    commit: Option<Value>,
}

fn valid_commit(c: &str) -> bool {
    matches!(c.len(), 40 | 64) && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

async fn start(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    body: Result<Json<Body>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let mut e = Errors::default();
    let node = e.required_str("node", &body.node).map(str::to_owned);
    let commit = e.optional_str("commit", &body.commit).map(str::to_owned);
    if commit.as_deref().is_some_and(|c| !valid_commit(c)) {
        e.add("commit", "must be a full lowercase hex commit id");
    }
    e.finish()?;
    let node = node.expect("validated");
    let p = find_project(&slug).await?;
    let kind: ProjectType = p.kind.parse().expect("stored type is valid");
    if !kind.has_repository() {
        return Err(ApiError::conflict(
            "project.repository_required",
            format!(
                "project {} holds no repository, so it has no source",
                p.slug
            ),
        ));
    }
    let n = db::get_node(&node)
        .await?
        .ok_or_else(|| ApiError::validation("node", format!("node {node} not found")))?;
    if !n
        .roles
        .iter()
        .any(|r| r.role == "app-dev" && r.status == "active")
    {
        return Err(ApiError::conflict(
            "instance.host_unavailable",
            format!("node {} has no active app-dev role", n.name),
        ));
    }
    let id = p.id;
    let input = json!({"project_id": id, "commit": commit});
    let node = n.name.clone();
    let op = operations::start(&state, &n.name, DETECT, input, move |s| {
        detect_job(s, node, id, commit)
    })
    .await?;
    Ok(accepted(op))
}

async fn detect_job(state: AppState, node: String, id: i64, commit: Option<String>) -> JobResult {
    let p = pdb::get_project_by_id(id)
        .await
        .map_err(db_err)?
        .ok_or("the Project was removed")?;
    let kind: ProjectType = p.kind.parse().map_err(|e: String| e)?;
    let url = p.repository_url.clone().ok_or_else(|| {
        JobError::coded(
            "project.repository_required",
            "the Project holds no repository",
        )
    })?;
    require_online(&state, &node).await?;
    let source_token =
        crate::github::source_token(&state.github_api, &p, crate::github::Access::Read)
            .await?
            .map(|t| t.token);
    let read = send_action(
        &state,
        &node,
        action::PROJECT_SOURCE,
        json!({
            "project_id": p.id,
            "repository_url": url,
            "source_token": source_token,
            "branch": p.default_branch,
            "commit": commit,
            "paths": detect::read_paths(kind, p.root.as_deref()),
        }),
    )
    .await?;
    if !read["branch"]
        .as_str()
        .is_some_and(orbit_proto::is_valid_branch)
        || !read["head"].as_str().is_some_and(valid_commit)
        || !read["files"].is_object()
    {
        return Err(JobError::coded(
            "project.source_unavailable",
            "the agent returned invalid source facts",
        ));
    }
    Ok(classified(kind, p.root.as_deref(), &read))
}

/// The Operation's result from the agent's read: the facts, the type the source looks like and whether it is the
/// Project's, and whether a `.env.example` was found. File contents stay out.
pub fn classified(kind: ProjectType, root: Option<&str>, read: &Value) -> Value {
    let empty = serde_json::Map::new();
    let files = read["files"].as_object().unwrap_or(&empty);
    let paths = detect::source_paths(kind, root);
    let facts = detect::facts(kind, &paths, files);
    let detected = detect::detected_type(&detect::application_dir(root), files);
    json!({
        "branch": read["branch"],
        "head": read["head"],
        "php_version": facts.php_version,
        "laravel": facts.laravel,
        "source_profile_error": facts.source_profile_error,
        "detected_type": detected.map(ProjectType::as_str),
        "type_matches": detected.is_none_or(|d| d == kind),
        "template": files.get(&paths.template).map(detect::EntryPoint::of) == Some(detect::EntryPoint::Regular),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_result_classifies_the_read_and_keeps_contents_out() {
        let read = json!({"branch": "main", "head": "a".repeat(40), "files": {
            ".env.example": {"mode": "100644", "content": "APP_KEY=secret-looking"},
            "composer.json": {"mode": "100644", "content": r#"{"require": {"php": "^8.3", "laravel/framework": "^12"}}"#},
            "artisan": {"mode": "100755", "content": "#!/usr/bin/env php"},
            "bin/console": null, "package.json": null,
        }});
        let out = classified(ProjectType::LaravelApp, Some("public"), &read);
        assert_eq!(out["php_version"], "8.5");
        assert_eq!(out["laravel"], true);
        assert_eq!(out["detected_type"], "laravel-app");
        assert_eq!(out["type_matches"], true);
        assert_eq!(out["template"], true);
        assert!(!out.to_string().contains("secret-looking"));
        let as_package = classified(ProjectType::NodePackage, Some("."), &read);
        assert_eq!(as_package["type_matches"], false);
        assert_eq!(as_package["php_version"], "8.5");
    }

    use crate::api::tests::{call, finished, state};
    use axum::http::{Method, StatusCode};
    use chrono::Utc;
    use laravel::Application;

    fn reading_agent() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, params| {
                assert_eq!(kind, action::PROJECT_SOURCE);
                assert_eq!(params["branch"], "main");
                let revision = params["commit"].as_str().map_or(b'b', |c| c.as_bytes()[0]);
                let files = match revision {
                    b'b' => json!({
                    "composer.json": {"mode": "100644", "content": r#"{"require": {"laravel/framework": "^12"}}"#},
                    "artisan": {"mode": "100755", "content": ""},
                    }),
                    b'c' => json!({"composer.json": null, "artisan": null}),
                    b'd' => json!({
                        "composer.json": {"mode": "100644", "content": r#"{"require": {"laravel/framework": "^12"}}"#},
                        "artisan": {"mode": "120000", "content": null},
                        ".env.example": {"mode": "120000", "content": null},
                    }),
                    b'e' => return Ok(json!({"files": {}})),
                    _ => {
                        return Err(orbit_proto::ActionError::coded(
                            "project.source_commit_unknown",
                            "revision is outside the branch",
                        ));
                    }
                };
                Ok(
                    json!({"branch": "main", "head": char::from(revision).to_string().repeat(40), "files": files}),
                )
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = reading_agent)]
    async fn source_reads_on_an_app_dev_node_and_answers_the_facts(app: Application) {
        let s = state(&app).await;
        db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        db::set_role("dev", "app-dev", "active", Utc::now())
            .await
            .unwrap();
        db::insert_node("db", "h", &["database".into()], Utc::now())
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        crate::presence::test_seen("dev", "0.1.0", Utc::now())
            .await
            .unwrap();
        for body in [
            json!({"slug": "shop", "type": "laravel-app", "repository_url": "https://github.com/acme/shop.git",
                "root": "public", "default_branch": "main"}),
            json!({"slug": "box", "type": "generic"}),
        ] {
            let (st, res) = call(&s, Method::POST, "/api/v1/projects", Some(body)).await;
            assert_eq!(st, StatusCode::CREATED, "{res}");
        }
        let (st, body) = call(
            &s,
            Method::POST,
            "/api/v1/projects/box/source",
            Some(json!({"node": "dev"})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "project.repository_required");
        let (st, body) = call(
            &s,
            Method::POST,
            "/api/v1/projects/shop/source",
            Some(json!({"node": "db"})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "instance.host_unavailable");
        let (st, body) = call(
            &s,
            Method::POST,
            "/api/v1/projects/shop/source",
            Some(json!({"node": "dev", "commit": "abc"})),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (st, body) = call(
            &s,
            Method::POST,
            "/api/v1/projects/shop/source",
            Some(json!({"node": "dev"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["kind"], DETECT);
        let op = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(op["status"], "succeeded", "{op}");
        assert_eq!(op["result"]["laravel"], true);
        assert_eq!(op["result"]["php_version"], "8.5");
        for (revision, expected_status, php, profile) in [
            ("c", "succeeded", Value::Null, Value::Null),
            (
                "d",
                "succeeded",
                Value::Null,
                json!("app-dev.laravel_source_invalid"),
            ),
            ("e", "failed", Value::Null, Value::Null),
            ("f", "failed", Value::Null, Value::Null),
        ] {
            let commit = revision.repeat(40);
            let (st, body) = call(
                &s,
                Method::POST,
                "/api/v1/projects/shop/source",
                Some(json!({"node": "dev", "commit": commit})),
            )
            .await;
            assert_eq!(st, StatusCode::ACCEPTED, "{body}");
            let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], expected_status, "{done}");
            if expected_status == "succeeded" {
                assert_eq!(done["result"]["head"], commit);
                assert_eq!(done["result"]["php_version"], php);
                assert_eq!(done["result"]["source_profile_error"], profile);
                assert_eq!(done["result"]["template"], false);
            } else {
                let code = if revision == "e" {
                    "project.source_unavailable"
                } else {
                    "project.source_commit_unknown"
                };
                assert!(done["error"].as_str().unwrap().starts_with(code), "{done}");
            }
        }
        assert_eq!(op["result"]["detected_type"], "laravel-app");
        assert_eq!(op["result"]["template"], false);
        let run = &agent.runs()[0];
        assert_eq!(
            run.params["paths"],
            json!([
                ".env.example",
                "composer.json",
                "artisan",
                "bin/console",
                "package.json"
            ])
        );
    }
}
