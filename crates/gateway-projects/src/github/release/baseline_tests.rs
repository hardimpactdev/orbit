use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path as AxumPath, Query, State},
    http::StatusCode,
    routing::{get, patch, post},
};
use chrono::{TimeDelta, Utc};
use orbit_gateway_test_support::github::{TEST_KEY, store_app};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::*;

const SOURCE: &str = "b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1";
const REPO: &str = "hardimpactdev/orbit";

/// What the mock GitHub holds, and how it answers.
#[derive(Default)]
struct Hub {
    release: Option<u64>,
    /// Asset name -> bytes on `releases-promoted`.
    assets: BTreeMap<String, Vec<u8>>,
    variable: Option<String>,
    /// The installation approved `actions_variables: write`.
    variables_permission: bool,
    /// The token mint grants the permission, but the variable write answers 403 anyway.
    variable_forbidden: bool,
    /// The asset upload fails.
    upload_fails: bool,
    /// Requests in order, as `METHOD path`.
    log: Vec<String>,
}

type Shared = Arc<Mutex<Hub>>;

async fn start(hub: Hub) -> (String, Shared) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let shared: Shared = Arc::new(Mutex::new(hub));
    let upload_base = base.clone();
    let app = Router::new()
        .route(
            "/repos/hardimpactdev/orbit/installation",
            get(|| async { Json(json!({"id": 77})) }),
        )
        .route(
            "/app/installations/77/access_tokens",
            post(|State(s): State<Shared>, Json(body): Json<Value>| async move {
                let mut hub = s.lock().unwrap();
                hub.log.push(format!("POST token {}", body["permissions"]));
                if body["permissions"]["actions_variables"] == "write" && !hub.variables_permission {
                    // GitHub refuses permissions the installation has not approved.
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        Json(json!({"message": "The permissions requested are not granted to this installation."})),
                    );
                }
                (
                    StatusCode::CREATED,
                    Json(json!({
                        "token": "ghs_baseline_test",
                        "expires_at": (Utc::now() + TimeDelta::hours(1)).to_rfc3339(),
                        "permissions": body["permissions"],
                    })),
                )
            }),
        )
        .route(
            "/repos/hardimpactdev/orbit/releases/tags/{tag}",
            get(
                move |State(s): State<Shared>, AxumPath(tag): AxumPath<String>| {
                    let upload_base = upload_base.clone();
                    async move {
                        let mut hub = s.lock().unwrap();
                        hub.log.push(format!("GET release {tag}"));
                        let Some(id) = hub.release.filter(|_| tag == PROMOTED_TAG) else {
                            return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
                        };
                        let assets: Vec<Value> = hub
                            .assets
                            .iter()
                            .enumerate()
                            .map(|(i, (name, bytes))| {
                                json!({"id": i + 1, "name": name, "state": "uploaded", "size": bytes.len()})
                            })
                            .collect();
                        (
                            StatusCode::OK,
                            Json(json!({
                                "id": id,
                                "tag_name": PROMOTED_TAG,
                                "draft": false,
                                "upload_url": format!("{upload_base}/uploads/{id}/assets{{?name,label}}"),
                                "assets": assets,
                            })),
                        )
                    }
                },
            ),
        )
        .route(
            "/repos/hardimpactdev/orbit/releases",
            post(|State(s): State<Shared>, Json(body): Json<Value>| async move {
                let mut hub = s.lock().unwrap();
                hub.log.push(format!("POST release {}", body["tag_name"]));
                assert_eq!(body["tag_name"], PROMOTED_TAG);
                assert_eq!(body["make_latest"], "false");
                hub.release = Some(9);
                (StatusCode::CREATED, Json(json!({"id": 9})))
            }),
        )
        .route(
            "/uploads/{id}/assets",
            post(
                |State(s): State<Shared>,
                 Query(q): Query<BTreeMap<String, String>>,
                 body: Bytes| async move {
                    let mut hub = s.lock().unwrap();
                    let name = q["name"].clone();
                    hub.log.push(format!("UPLOAD {name}"));
                    if hub.upload_fails {
                        return (StatusCode::BAD_GATEWAY, Json(json!({"message": "upload failed"})));
                    }
                    let size = body.len();
                    hub.assets.insert(name.clone(), body.to_vec());
                    (
                        StatusCode::CREATED,
                        Json(json!({"id": 1, "name": name, "state": "uploaded", "size": size})),
                    )
                },
            ),
        )
        .route(
            "/repos/hardimpactdev/orbit/actions/variables/{name}",
            patch(
                |State(s): State<Shared>, AxumPath(name): AxumPath<String>, Json(body): Json<Value>| async move {
                    let mut hub = s.lock().unwrap();
                    hub.log.push(format!("PATCH variable {name}"));
                    if hub.variable_forbidden {
                        return StatusCode::FORBIDDEN;
                    }
                    if hub.variable.is_none() {
                        return StatusCode::NOT_FOUND;
                    }
                    hub.variable = body["value"].as_str().map(str::to_owned);
                    StatusCode::NO_CONTENT
                },
            )
            .get(|State(s): State<Shared>, AxumPath(_name): AxumPath<String>| async move {
                let hub = s.lock().unwrap();
                match &hub.variable {
                    Some(value) => (StatusCode::OK, Json(json!({"name": PROMOTED_VARIABLE, "value": value}))),
                    None => (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"}))),
                }
            }),
        )
        .route(
            "/repos/hardimpactdev/orbit/actions/variables",
            post(|State(s): State<Shared>, Json(body): Json<Value>| async move {
                let mut hub = s.lock().unwrap();
                hub.log.push("POST variable".to_owned());
                assert_eq!(body["name"], PROMOTED_VARIABLE);
                hub.variable = body["value"].as_str().map(str::to_owned);
                StatusCode::CREATED
            }),
        )
        .with_state(shared.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, shared)
}

fn promoted_manifest() -> (Vec<u8>, String) {
    let bytes = format!(
        "{{\n  \"outcome\": \"candidate\",\n  \"schema\": \"orbit-release-manifest/1\",\n  \"source_commit\": \"{SOURCE}\",\n  \"version\": \"1.0.0\"\n}}\n"
    )
    .into_bytes();
    let digest = sha256_hex(&bytes);
    (bytes, digest)
}

fn settings() -> Settings {
    Settings::new(REPO, "Required checks".into()).unwrap()
}

/// `tools/ci-plan/github.py` `release_base` as CI runs it against this mock: the variable names a
/// digest, the asset of that name must have it, and the base is the manifest's source commit.
fn release_base(hub: &Hub) -> Result<(String, String), String> {
    let digest = hub.variable.clone().ok_or("no promotion yet")?;
    let bytes = hub
        .assets
        .get(&promoted_asset(&digest))
        .ok_or("the promoted asset is missing")?;
    if sha256_hex(bytes) != digest {
        return Err("the promoted manifest does not have the promotion digest".into());
    }
    let manifest: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if manifest["schema"] != "orbit-release-manifest/1" || manifest["outcome"] != "candidate" {
        return Err("not a production candidate".into());
    }
    let source = manifest["source_commit"].as_str().ok_or("no source")?;
    Ok((digest, source.to_owned()))
}

#[laravel::test(app = crate::app::testing)]
async fn promotion_round_trips_to_the_next_release_base(_app: laravel::Application) {
    store_app(TEST_KEY).await;
    let (api, hub) = start(Hub {
        variables_permission: true,
        ..Hub::default()
    })
    .await;
    let (bytes, digest) = promoted_manifest();
    assert_eq!(
        release_base(&hub.lock().unwrap()),
        Err("no promotion yet".into())
    );

    settings()
        .publish_promoted_baseline(&api, &digest, &bytes)
        .await
        .unwrap();
    {
        let state = hub.lock().unwrap();
        // The exact bytes, content-addressed, on the release created for them.
        assert_eq!(state.release, Some(9));
        assert_eq!(state.assets.get(&promoted_asset(&digest)), Some(&bytes));
        assert_eq!(
            release_base(&state),
            Ok((digest.clone(), SOURCE.to_owned())),
            "the next release_base resolves the promoted SHA-256 and source commit"
        );
        // The asset was uploaded before the variable was created.
        let upload = state
            .log
            .iter()
            .position(|l| l.starts_with("UPLOAD"))
            .unwrap();
        let variable = state.log.iter().position(|l| l == "POST variable").unwrap();
        assert!(upload < variable, "{:?}", state.log);
    }

    // A retry keeps the uploaded asset and updates the existing variable in place.
    settings()
        .publish_promoted_baseline(&api, &digest, &bytes)
        .await
        .unwrap();
    let state = hub.lock().unwrap();
    assert_eq!(
        state.log.iter().filter(|l| l.starts_with("UPLOAD")).count(),
        1
    );
    assert!(state.log.iter().any(|l| l.starts_with("PATCH variable")));
    assert_eq!(state.variable.as_deref(), Some(digest.as_str()));
}

#[laravel::test(app = crate::app::testing)]
async fn a_failed_asset_upload_never_advances_the_variable(_app: laravel::Application) {
    store_app(TEST_KEY).await;
    let (bytes, digest) = promoted_manifest();
    let previous = "e".repeat(64);
    let (api, hub) = start(Hub {
        release: Some(9),
        variables_permission: true,
        upload_fails: true,
        variable: Some(previous.clone()),
        ..Hub::default()
    })
    .await;
    let error = settings()
        .publish_promoted_baseline(&api, &digest, &bytes)
        .await
        .unwrap_err();
    assert!(matches!(error, BaselineError::Asset(_)), "{error:?}");
    {
        let state = hub.lock().unwrap();
        assert_eq!(state.variable.as_deref(), Some(previous.as_str()));
        assert!(
            !state
                .log
                .iter()
                .any(|l| l.contains("variable") || l.contains("actions_variables")),
            "{:?}",
            state.log
        );
    }

    // Bytes that are not the digest's are refused before anything is written.
    let error = settings()
        .publish_promoted_baseline(&api, &digest, b"tampered\n")
        .await
        .unwrap_err();
    assert!(matches!(error, BaselineError::Invalid(_)), "{error:?}");
}

#[laravel::test(app = crate::app::testing)]
async fn a_variable_403_keeps_the_asset_and_reports_the_missing_permission(
    _app: laravel::Application,
) {
    store_app(TEST_KEY).await;
    let (bytes, digest) = promoted_manifest();
    // An installation that never approved the Variables permission: the token mint is refused.
    let (api, hub) = start(Hub::default()).await;
    let error = settings()
        .publish_promoted_baseline(&api, &digest, &bytes)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        BaselineError::VariablePermission(VARIABLE_PERMISSION_MESSAGE.into())
    );
    assert_eq!(error.code(), "release_promotion.github_permission_required");
    assert!(error.message().contains("Variables (write)"));
    {
        let state = hub.lock().unwrap();
        assert_eq!(state.assets.get(&promoted_asset(&digest)), Some(&bytes));
        assert_eq!(state.variable, None);
    }

    // A granted token whose variable write still answers 403 is the same actionable refusal.
    {
        let mut state = hub.lock().unwrap();
        state.variables_permission = true;
        state.variable_forbidden = true;
    }
    let error = settings()
        .write_promoted_variable(&api, &digest)
        .await
        .unwrap_err();
    assert!(matches!(error, BaselineError::VariablePermission(_)));

    // After approval the variable write retries cleanly; the asset is not uploaded again.
    hub.lock().unwrap().variable_forbidden = false;
    settings()
        .publish_promoted_baseline(&api, &digest, &bytes)
        .await
        .unwrap();
    let state = hub.lock().unwrap();
    assert_eq!(
        state.log.iter().filter(|l| l.starts_with("UPLOAD")).count(),
        1
    );
    assert_eq!(release_base(&state), Ok((digest, SOURCE.to_owned())));
}

#[test]
fn upload_targets_stay_on_github_or_the_local_test_origin() {
    let url = upload_target(
        "https://api.github.com",
        "https://uploads.github.com/repos/o/r/releases/9/assets{?name,label}",
        "orbit-release-manifest-x.json",
    )
    .unwrap();
    assert_eq!(
        url.as_str(),
        "https://uploads.github.com/repos/o/r/releases/9/assets?name=orbit-release-manifest-x.json"
    );
    for template in [
        "https://evil.example/repos/o/r/releases/9/assets{?name}",
        "http://uploads.github.com/repos/o/r/releases/9/assets{?name}",
        "https://user:pw@uploads.github.com/x{?name}",
    ] {
        assert!(
            upload_target("https://api.github.com", template, "a").is_err(),
            "{template}"
        );
    }
}
