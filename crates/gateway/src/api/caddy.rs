//! Adopted Caddy: Orbit takes over a node's own Caddy in place (an ingress node with its public sites and Let's
//! Encrypt certificates, a services node with its private sites), points one adopted site at another upstream, and puts
//! the backup back.
//!
//! - `GET /nodes/{node}/caddy`: the adoption, its sites and certificates, and the node's backups.
//! - `POST /nodes/{node}/caddy/adopt`: `caddy.adopt_inspect`, then `caddy.adopt` over the inspected Caddyfile. The agent
//!   backs up the configuration and the certificate storage, splits the sites into Orbit's sites folder, checks with
//!   `caddy adapt` that Caddy runs exactly what it ran before, and reloads once; every served certificate keeps its
//!   fingerprint, so nothing is issued again and no upstream moves.
//! - `PUT /nodes/{node}/caddy/sites/{site}`: `{"upstreams"}`. One adopted site forwards elsewhere, in one validated
//!   reload; the other sites stay as they are. This is how a Project's public site switches to another Router.
//! - `POST /nodes/{node}/caddy/restore`: `{"backup"?}` (the adoption's own backup by default). The backed-up Caddyfile
//!   goes back in one validated reload, and the adoption ends.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, rejection::JsonRejection},
    response::Response,
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use orbit_proto::{action, caddyfile};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, accepted, data, nodes::find_node};
use crate::{
    AppState,
    db::caddy as cdb,
    operations::{self, JobResult, db_err},
};

/// Operation kinds.
pub mod kind {
    pub const ADOPT: &str = "caddy.adopt";
    pub const SITE_UPDATE: &str = "caddy.site_update";
    pub const RESTORE: &str = "caddy.restore";
}

pub fn routes(route: &mut Router) {
    route.get("/nodes/{node}/caddy", show);
    route.post("/nodes/{node}/caddy/adopt", adopt);
    route.post("/nodes/{node}/caddy/restore", restore);
    route.put("/nodes/{node}/caddy/sites/{site}", site_update);
}

async fn show(Path(node): Path<String>) -> ApiResult<Json<Value>> {
    find_node(&node).await?;
    let adoption = cdb::get(&node).await?;
    let backups = cdb::backups(&node).await?;
    Ok(data(json!({"adoption": adoption, "backups": backups})))
}

/// The node is known, online, and no other Caddy change runs on it.
async fn admit(state: &AppState, node: &str) -> ApiResult<()> {
    let n = find_node(node).await?;
    super::require_online_at_request(state, &n, || {
        ApiError::conflict(
            "caddy.executor_unavailable",
            format!("node {node} is offline"),
        )
    })?;
    if cdb::busy(node).await? {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("another Caddy Operation holds node {node}; retry after it ends"),
        ));
    }
    Ok(())
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct AdoptBody {
    /// The node's Caddy unit, `caddy.service` by default.
    unit: Option<String>,
}

fn unit_name(unit: &str) -> bool {
    unit.len() <= 200
        && unit.strip_suffix(".service").is_some_and(|stem| {
            !stem.is_empty()
                && !stem.starts_with('-')
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"@_.:-".contains(&b))
        })
}

async fn adopt(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let body: AdoptBody = super::optional_json(&body)?;
    let unit = body.unit.unwrap_or_else(|| "caddy.service".into());
    if !unit_name(&unit) {
        return Err(ApiError::validation(
            "unit",
            "unit must be a systemd service name",
        ));
    }
    admit(&state, &node).await?;
    if cdb::get(&node)
        .await?
        .is_some_and(|a| a.status == cdb::status::ADOPTED)
    {
        return Err(ApiError::conflict(
            "caddy.already_adopted",
            format!("node {node}'s Caddy is adopted; restore its backup first"),
        ));
    }
    let n = node.clone();
    let op = operations::start(
        &state,
        &node,
        kind::ADOPT,
        json!({"unit": unit}),
        move |s| adopt_job(s, n, unit),
    )
    .await?;
    Ok(accepted(op))
}

async fn adopt_job(state: AppState, node: String, unit: String) -> JobResult {
    let inspected = operations::send_action(
        &state,
        &node,
        action::CADDY_ADOPT_INSPECT,
        json!({"unit": unit}),
    )
    .await?;
    if inspected["adopted"] == true {
        return Err("caddy.already_adopted: the node's Caddy is adopted already".into());
    }
    let sha256 = inspected["sha256"]
        .as_str()
        .ok_or("caddy.adopt_inspect answered no digest")?
        .to_owned();
    let answer = operations::send_action(
        &state,
        &node,
        action::CADDY_ADOPT,
        json!({"sha256": sha256, "unit": unit}),
    )
    .await?;
    cdb::record_adopted(&node, &answer, &inspected, Utc::now())
        .await
        .map_err(db_err)?;
    Ok(json!({
        "node": node,
        "backup": answer["backup"],
        "backup_path": answer["backup_path"],
        "sha256": answer["sha256"],
        "sites": answer["sites"].as_array().map(|s| s.iter().map(|v| json!({
            "name": v["name"], "hosts": v["hosts"], "upstreams": v["upstreams"],
        })).collect::<Vec<_>>()),
        "certificates": answer["certificates"],
        "served": answer["served"],
        "reloaded": answer["reloaded"],
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SiteBody {
    upstreams: Vec<String>,
}

/// The upstreams a Router hop names, each in the form Caddy takes ([`super::routes::normalize_upstream`]); `None`
/// unless there are 1 to 16 and all are valid.
fn normalize_upstreams(upstreams: &[String]) -> Option<Vec<String>> {
    if !(1..=16).contains(&upstreams.len()) {
        return None;
    }
    upstreams
        .iter()
        .map(|u| super::routes::normalize_upstream(u))
        .collect()
}

/// The adopted sites with `name` pointed at `upstreams`, in the shape the Gateway records.
pub fn retarget(sites: &Value, name: &str, upstreams: &[String]) -> Result<Value, String> {
    let list = sites.as_array().ok_or("the adoption records no sites")?;
    let mut found = false;
    let mut out = Vec::with_capacity(list.len());
    for site in list {
        let mut site = site.clone();
        if site["name"] == name {
            found = true;
            let text = site["text"].as_str().unwrap_or_default();
            let new = caddyfile::set_upstreams(text, upstreams)?;
            site["upstreams"] = json!(caddyfile::upstreams(&new));
            site["text"] = json!(new);
        }
        out.push(site);
    }
    if !found {
        return Err(format!("no adopted site {name}"));
    }
    Ok(Value::Array(out))
}

/// The `caddy.adopted_publish` params for the recorded sites.
pub fn publish_params(sites: &Value, mark: Option<&str>) -> Value {
    let sites: Vec<Value> = sites
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| json!({"name": s["name"], "text": s["text"]}))
        .collect();
    match mark {
        Some(m) => json!({"sites": sites, "mark": m}),
        None => json!({"sites": sites}),
    }
}

async fn site_update(
    state: Inject<AppState>,
    Path((node, site)): Path<(String, String)>,
    body: Result<Json<SiteBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let upstreams = normalize_upstreams(&body.upstreams).ok_or_else(|| {
        ApiError::conflict(
            "route.upstream_invalid",
            "upstreams must list 1 to 16 http:// or https:// upstreams with no path",
        )
    })?;
    admit(&state, &node).await?;
    let adoption = cdb::get(&node)
        .await?
        .filter(|a| a.status != cdb::status::RESTORED)
        .ok_or_else(|| {
            ApiError::conflict(
                "caddy.not_adopted",
                format!("Orbit does not publish node {node}'s sites"),
            )
        })?;
    retarget(&adoption.sites, &site, &upstreams).map_err(|e| {
        if e.starts_with("no adopted site") {
            ApiError::not_found(e)
        } else {
            ApiError::conflict("caddy.site_unsupported", e)
        }
    })?;
    let n = node.clone();
    let op = operations::start(
        &state,
        &node,
        kind::SITE_UPDATE,
        json!({"site": site, "upstreams": upstreams}),
        move |s| site_update_job(s, n, site, upstreams),
    )
    .await?;
    Ok(accepted(op))
}

async fn site_update_job(
    state: AppState,
    node: String,
    site: String,
    upstreams: Vec<String>,
) -> JobResult {
    let adoption = cdb::get(&node)
        .await
        .map_err(db_err)?
        .ok_or("caddy.not_adopted: the node's Caddy is not adopted")?;
    let before = adoption
        .sites
        .as_array()
        .and_then(|l| l.iter().find(|s| s["name"] == site.as_str()))
        .map(|s| s["upstreams"].clone());
    let sites = retarget(&adoption.sites, &site, &upstreams)?;
    let out = operations::send_action(
        &state,
        &node,
        action::CADDY_ADOPTED_PUBLISH,
        publish_params(&sites, None),
    )
    .await?;
    cdb::set_sites(&node, &sites, Utc::now())
        .await
        .map_err(db_err)?;
    Ok(json!({"node": node, "site": site, "before": before, "upstreams": upstreams, "caddy": out}))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RestoreBody {
    backup: Option<String>,
}

async fn restore(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let body: RestoreBody = super::optional_json(&body)?;
    admit(&state, &node).await?;
    let backups = cdb::backups(&node).await?;
    let backup = match body.backup {
        Some(b) => backups.into_iter().find(|x| x.backup == b),
        None => {
            let adopted = cdb::get(&node)
                .await?
                .filter(|a| a.status == cdb::status::ADOPTED)
                .and_then(|a| a.backup);
            adopted.and_then(|b| backups.into_iter().find(|x| x.backup == b))
        }
    }
    .ok_or_else(|| ApiError::not_found(format!("no such backup of node {node}")))?;
    let n = node.clone();
    let id = backup.backup.clone();
    let op = operations::start(
        &state,
        &node,
        kind::RESTORE,
        json!({"backup": backup.backup}),
        move |s| restore_job(s, n, id),
    )
    .await?;
    Ok(accepted(op))
}

async fn restore_job(state: AppState, node: String, backup: String) -> JobResult {
    let out = operations::send_action(
        &state,
        &node,
        action::CADDY_ADOPT_RESTORE,
        json!({"backup": backup}),
    )
    .await?;
    cdb::record_restored(
        &node,
        &backup,
        out["sha256"].as_str().unwrap_or_default(),
        Utc::now(),
    )
    .await
    .map_err(db_err)?;
    Ok(json!({"node": node, "backup": backup, "caddy": out}))
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use laravel::Application;

    use super::*;
    use crate::api::tests::{call, state};
    use crate::db;

    fn sites() -> Value {
        json!([
            {"name": "route-389", "upstreams": ["https://10.0.0.4"],
             "text": "nckrtl.com {\n    tls force_automate\n    reverse_proxy https://10.0.0.4 {\n        header_up Host nckrtl.com\n    }\n}\n"},
            {"name": "route-277", "upstreams": ["http://10.0.0.6:8095"],
             "text": "sync.mealou.app {\n    reverse_proxy http://10.0.0.6:8095\n}\n"},
        ])
    }

    #[test]
    fn an_empty_body_is_the_default_even_with_a_json_content_type() {
        assert_eq!(
            crate::api::optional_json::<AdoptBody>(b"").unwrap().unit,
            None
        );
        assert_eq!(
            crate::api::optional_json::<AdoptBody>(b" \n").unwrap().unit,
            None
        );
        assert_eq!(
            crate::api::optional_json::<AdoptBody>(br#"{"unit":"caddy.service"}"#)
                .unwrap()
                .unit
                .as_deref(),
            Some("caddy.service")
        );
        assert!(crate::api::optional_json::<RestoreBody>(br#"{"x":1}"#).is_err());
    }

    #[test]
    fn retarget_moves_one_site_and_keeps_the_others_byte_for_byte() {
        let out = retarget(&sites(), "route-389", &["https://10.0.0.4:8443".into()]).unwrap();
        assert_eq!(out[0]["upstreams"], json!(["https://10.0.0.4:8443"]));
        assert!(
            out[0]["text"].as_str().unwrap().contains(
                "reverse_proxy https://10.0.0.4:8443 {\n        header_up Host nckrtl.com"
            )
        );
        assert_eq!(out[1], sites()[1]);
        assert!(retarget(&sites(), "route-1", &["https://a".into()]).is_err());
    }

    #[test]
    fn publish_params_carry_names_and_texts_and_the_mark() {
        let p = publish_params(&sites(), Some("ingress-2"));
        assert_eq!(p["mark"], "ingress-2");
        assert_eq!(p["sites"][1]["name"], "route-277");
        assert!(p["sites"][1].get("upstreams").is_none());
        assert!(publish_params(&sites(), None).get("mark").is_none());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn adopt_needs_an_online_node_and_a_unit_name(app: Application) {
        let s = state(&app).await;
        let (status, _) = call(&s, Method::POST, "/api/v1/nodes/edge/caddy/adopt", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        db::insert_node("edge", "h", &["ingress".into()], Utc::now())
            .await
            .unwrap();
        let (status, res) = call(&s, Method::POST, "/api/v1/nodes/edge/caddy/adopt", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "caddy.executor_unavailable");
        let (status, _) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/edge/caddy/adopt",
            Some(json!({"unit": "caddy; rm -rf"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        db::test_heartbeat("edge", Utc::now()).await.unwrap();
        let (status, _) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/edge/caddy/adopt",
            Some(json!({"units": "caddy.service"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, res) = call(&s, Method::POST, "/api/v1/nodes/edge/caddy/adopt", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "caddy.adopt");
        // One Caddy Operation per node at a time.
        let (status, res) = call(&s, Method::POST, "/api/v1/nodes/edge/caddy/adopt", None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "operation.target_busy");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_recorded_adoption_shows_and_switches_one_site(app: Application) {
        let s = state(&app).await;
        db::insert_node("edge", "h", &["ingress".into()], Utc::now())
            .await
            .unwrap();
        db::test_heartbeat("edge", Utc::now()).await.unwrap();
        let answer = json!({"unit": "caddy.service", "caddyfile": "/etc/caddy/Caddyfile", "sha256": "ab",
            "backup": "20261207T100000Z", "backup_path": "/var/lib/orbit/adopted-caddy/backups/20261207T100000Z",
            "sites": sites(), "certificates": [{"domain": "nckrtl.com", "sha256": "cd"}]});
        let inspected = json!({"storage": "/var/lib/caddy/.local/share/caddy", "https_port": 443,
            "preamble": "{\n}\n", "sha256": "ef"});
        cdb::record_adopted("edge", &answer, &inspected, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(&s, Method::GET, "/api/v1/nodes/edge/caddy", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(res["data"]["adoption"]["status"], "adopted");
        assert_eq!(res["data"]["backups"][0]["sha256"], "ef");
        // Adopting twice is refused; restoring names the adoption's backup.
        let (status, res) = call(&s, Method::POST, "/api/v1/nodes/edge/caddy/adopt", None).await;
        assert_eq!(
            (status, res["error"]["code"].clone()),
            (StatusCode::CONFLICT, json!("caddy.already_adopted"))
        );
        let uri = "/api/v1/nodes/edge/caddy/sites/route-389";
        let (status, _) = call(
            &s,
            Method::PUT,
            uri,
            Some(json!({"upstreams": ["10.0.0.4:8443"]})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = call(
            &s,
            Method::PUT,
            "/api/v1/nodes/edge/caddy/sites/route-9",
            Some(json!({"upstreams": ["https://10.0.0.4:8443"]})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, res) = call(
            &s,
            Method::PUT,
            uri,
            Some(json!({"upstreams": ["https://10.0.0.4:8443"]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "caddy.site_update");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn restore_names_a_known_backup(app: Application) {
        let s = state(&app).await;
        db::insert_node("edge", "h", &["ingress".into()], Utc::now())
            .await
            .unwrap();
        db::test_heartbeat("edge", Utc::now()).await.unwrap();
        let (status, _) = call(&s, Method::POST, "/api/v1/nodes/edge/caddy/restore", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/edge/caddy/restore",
            Some(json!({"backup": "nope"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    const BEARER_SITE_TEXT: &str = "api.example.com {\n    reverse_proxy https://10.0.0.4 {\n        header_up Authorization \"Bearer upstream-secret-token-12345\"\n    }\n}\n";
    const CADDY_DIGEST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    static PUBLISHED_SITES: std::sync::LazyLock<std::sync::Mutex<Vec<Value>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

    fn bearer_caddy_agent() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
                action::CADDY_ADOPT_INSPECT => Ok(json!({
                    "adopted": false,
                    "unit": "caddy.service",
                    "caddyfile": "/etc/caddy/Caddyfile",
                    "sha256": CADDY_DIGEST,
                    "storage": "/var/lib/caddy/.local/share/caddy",
                    "https_port": 443,
                    "preamble": "{\n}\n",
                    "sites": [{
                        "name": "api.example.com",
                        "file": "adopted-000-api.example.com.caddy",
                        "addresses": ["api.example.com"],
                        "hosts": ["api.example.com"],
                        "upstreams": ["https://10.0.0.4"],
                        "text": BEARER_SITE_TEXT
                    }],
                    "certificates": []
                })),
                action::CADDY_ADOPT => Ok(json!({
                    "unit": "caddy.service",
                    "caddyfile": "/etc/caddy/Caddyfile",
                    "sha256": CADDY_DIGEST,
                    "backup": "20261207T100000Z",
                    "backup_path": "/var/lib/orbit/adopted-caddy/backups/20261207T100000Z",
                    "sites": [{
                        "name": "api.example.com",
                        "file": "adopted-000-api.example.com.caddy",
                        "addresses": ["api.example.com"],
                        "hosts": ["api.example.com"],
                        "upstreams": ["https://10.0.0.4"],
                        "text": BEARER_SITE_TEXT
                    }],
                    "certificates": [],
                    "served": {"api.example.com": CADDY_DIGEST},
                    "reloaded": true
                })),
                action::CADDY_ADOPTED_PUBLISH => {
                    PUBLISHED_SITES.lock().unwrap().push(params.clone());
                    Ok(json!({"written": ["adopted-000-api.example.com.caddy"], "reloaded": true}))
                }
                _ => Ok(json!({})),
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = bearer_caddy_agent)]
    async fn caddy_adopt_and_site_update_round_trip_bearer_header_intact(app: Application) {
        PUBLISHED_SITES.lock().unwrap().clear();
        let s = state(&app).await;
        db::insert_node("edge", "h", &["ingress".into()], Utc::now())
            .await
            .unwrap();
        let seal_key = s.bus.agent().unwrap().seal_key("edge");
        db::record_seal_key("edge", &seal_key).await.unwrap();
        db::test_heartbeat("edge", Utc::now()).await.unwrap();

        let (status, adopted) =
            call(&s, Method::POST, "/api/v1/nodes/edge/caddy/adopt", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{adopted}");
        let done = crate::api::tests::finished(&s, adopted["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let stored = cdb::get("edge").await.unwrap().unwrap();
        assert_eq!(stored.sites[0]["text"], BEARER_SITE_TEXT);

        let (status, updated) = call(
            &s,
            Method::PUT,
            "/api/v1/nodes/edge/caddy/sites/api.example.com",
            Some(json!({"upstreams": ["https://10.0.0.9:8443"]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{updated}");
        let done = crate::api::tests::finished(&s, updated["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let published = PUBLISHED_SITES.lock().unwrap();
        let sent_text = published.last().unwrap()["sites"][0]["text"]
            .as_str()
            .unwrap();
        assert!(
            sent_text.contains("header_up Authorization \"Bearer upstream-secret-token-12345\""),
            "published site text lost Bearer header: {sent_text}"
        );
        assert!(
            sent_text.contains("reverse_proxy https://10.0.0.9:8443"),
            "published site text did not retarget upstream: {sent_text}"
        );
    }
}
