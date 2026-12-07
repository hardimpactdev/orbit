//! Route routes: create, list, show, destroy and retarget Routes, and converge a node's Caddy.
//!
//! Fields, rules and refusal codes follow Orbit's StoreRouteRequest, SetRouteTargetRequest and
//! the route actions. A Route is served by one node's `<prefix>-caddy`: every change sends
//! that node `route.caddy_converge` with all Routes it serves; the agent writes one site file
//! per Route, validates the whole configuration, swaps it in and reloads Caddy. Orbit's
//! certificate authority, private DNS, cluster Ingress and publication holds are not part of
//! this Gateway; a private Route uses Caddy's internal certificate authority instead.

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
    routing::{get, post, put},
};
use chrono::Utc;
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit};
use crate::{
    AppState,
    db::{
        self, OperationFilter, Status,
        routes::{self as rdb, NewRoute, Route},
    },
    operations::{self, JobResult, is_online},
};

/// Operation kinds.
pub mod kind {
    pub const CREATE: &str = "route.create";
    pub const DESTROY: &str = "route.destroy";
    pub const TARGET_SET: &str = "route.target_set";
    pub const CADDY_CONVERGE: &str = "route.caddy_converge";
    pub const ALL: [&str; 4] = [CREATE, DESTROY, TARGET_SET, CADDY_CONVERGE];
}

/// Roles that install Caddy, so a node with one of them can serve Routes.
const CADDY_ROLES: [&str; 3] = ["app-dev", "app-prod", "websocket"];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/routes", get(list).post(create))
        .route("/routes/converge", post(converge_node))
        .route("/routes/{route}", get(show).delete(destroy))
        .route("/routes/{route}/target", put(target_set))
}

fn view(r: Route) -> Value {
    let mut v = json!(r);
    v["targets"] = json!(r.instance_id.into_iter().collect::<Vec<_>>());
    v
}

fn find(state: &AppState, id: &str) -> ApiResult<Route> {
    let not_found = || ApiError::not_found(format!("route {id} not found"));
    let id: i64 = id.parse().map_err(|_| not_found())?;
    rdb::get(&state.db.lock().unwrap(), id)?.ok_or_else(not_found)
}

// ---- validation ----

/// A domain: lowercase labels of letters, digits and `-`, a leading `*.` allowed, at most 253.
pub fn normalize_domain(domain: &str) -> Option<String> {
    let d = domain.trim().to_ascii_lowercase();
    if d.is_empty() || d.len() > 253 {
        return None;
    }
    let rest = d.strip_prefix("*.").unwrap_or(&d);
    let ok = rest.split('.').all(|label| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    });
    ok.then_some(d)
}

/// An upstream is `http://` or `https://`, a host (name, IPv4 or bracketed IPv6) and an
/// optional port; nothing Caddy would read as more configuration.
pub fn valid_upstream(upstream: &str) -> bool {
    let Some(rest) = upstream
        .strip_prefix("http://")
        .or_else(|| upstream.strip_prefix("https://"))
    else {
        return false;
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
        let Some((addr, after)) = v6.split_once(']') else {
            return false;
        };
        if addr.is_empty() || !addr.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return false;
        }
        match after {
            "" => (addr, None),
            a => match a.strip_prefix(':') {
                Some(p) => (addr, Some(p)),
                None => return false,
            },
        }
    } else {
        match rest.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (rest, None),
        }
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && (host.contains(':')
            || host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'));
    let port_ok = port.is_none_or(|p| p.parse::<u16>().is_ok_and(|p| p > 0));
    host_ok && port_ok && upstream.len() <= 253
}

/// A web root is a normalized relative path inside the checkout: never `.`, absolute, or `..`.
pub fn valid_web_root(root: &str) -> bool {
    !root.is_empty()
        && root.len() <= 255
        && root.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

fn domain_conflict(domain: &str) -> ApiError {
    ApiError::conflict(
        "route.target_conflict",
        format!("another Route already serves {domain}"),
    )
}

/// The node must hold a Caddy role and be online, and no other Route change may be running on it.
fn serving_node(state: &AppState, node: &str) -> ApiResult<db::Node> {
    let n = db::get_node(&state.db.lock().unwrap(), node)?
        .ok_or_else(|| ApiError::not_found(format!("node {node} not found")))?;
    if !n
        .roles
        .iter()
        .any(|r| r.status == "active" && CADDY_ROLES.contains(&r.role.as_str()))
    {
        return Err(ApiError::conflict(
            "route.executor_unavailable",
            format!(
                "node {node} has no active app-dev, app-prod or websocket role, so it runs no Caddy"
            ),
        ));
    }
    if !is_online(n.last_seen, Utc::now()) {
        return Err(ApiError::conflict(
            "route.executor_unavailable",
            format!("node {node} is offline"),
        ));
    }
    refuse_held(state, node)?;
    Ok(n)
}

fn refuse_held(state: &AppState, node: &str) -> ApiResult<()> {
    let conn = state.db.lock().unwrap();
    for k in kind::ALL {
        let running = db::list_operations(
            &conn,
            &OperationFilter {
                node: Some(node),
                kind: Some(k),
                status: Some(Status::Running),
                before: None,
            },
            1,
        )?;
        if !running.is_empty() {
            return Err(ApiError::conflict(
                "route.publication_held",
                format!("another Route change ({k}) is running on node {node}"),
            ));
        }
    }
    Ok(())
}

// ---- create ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    domain: String,
    publication: Option<String>,
    instance_id: Option<i64>,
    web_root: Option<String>,
    node: Option<String>,
    upstream: Option<String>,
    process_id: Option<i64>,
    ingress_node_id: Option<i64>,
}

/// Checks the body's shape and returns the Route to record. An app Route's node comes from
/// its Instance, which the caller resolves.
fn validate_create(b: &CreateBody, suffix: &str) -> ApiResult<NewRoute> {
    let domain = normalize_domain(&b.domain).ok_or_else(|| {
        ApiError::validation("domain must be a hostname of letters, digits, - and ., at most 253")
    })?;
    let publication = b.publication.as_deref().unwrap_or("private");
    if !["private", "public"].contains(&publication) {
        return Err(ApiError::validation(
            "publication must be private or public",
        ));
    }
    if publication == "private" && !domain.ends_with(&format!(".{suffix}")) {
        return Err(ApiError::validation(format!(
            "a private domain must end in .{suffix}"
        )));
    }
    if b.process_id.is_some() || b.ingress_node_id.is_some() {
        return Err(ApiError::validation(
            "process_id and ingress_node_id are not supported: Routes to a Process come with the process family",
        ));
    }
    let route = |node: String, instance_id, web_root, upstream| NewRoute {
        domain: domain.clone(),
        publication: publication.into(),
        node,
        instance_id,
        web_root,
        upstream,
    };
    match (b.instance_id, &b.node, &b.upstream) {
        (Some(id), None, None) => {
            if id < 1 {
                return Err(ApiError::validation(
                    "instance_id must be a positive integer",
                ));
            }
            if let Some(root) = &b.web_root
                && !valid_web_root(root)
            {
                return Err(ApiError::validation(
                    "web_root must be a relative path inside the checkout, without . or ..",
                ));
            }
            Ok(route(String::new(), Some(id), b.web_root.clone(), None))
        }
        (Some(_), _, _) => Err(ApiError::validation(
            "instance_id cannot be combined with node or upstream",
        )),
        (None, Some(node), Some(upstream)) => {
            if b.web_root.is_some() {
                return Err(ApiError::validation("web_root requires instance_id"));
            }
            if !valid_upstream(upstream) {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "route.upstream_invalid",
                    "upstream must be an http:// or https:// URL with a host and an optional port",
                ));
            }
            Ok(route(node.clone(), None, None, Some(upstream.clone())))
        }
        (None, Some(_), None) => Err(ApiError::validation("a custom proxy needs upstream")),
        (None, None, Some(_)) => Err(ApiError::validation("upstream requires node")),
        (None, None, None) => Err(ApiError::validation(
            "name the target: instance_id, or node with upstream",
        )),
    }
}

async fn create(
    State(state): State<AppState>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let mut new = validate_create(&body, &state.domain_suffix)?;
    if let Some(id) = new.instance_id {
        let target = rdb::instance_target(&state.db.lock().unwrap(), id)?
            .ok_or_else(|| ApiError::not_found(format!("instance {id} not found")))?;
        new.node = target.node;
    }
    serving_node(&state, &new.node)?;
    let id = rdb::insert(&state.db.lock().unwrap(), &new, Utc::now())?
        .ok_or_else(|| domain_conflict(&new.domain))?;
    let input = json!({"route_id": id, "domain": new.domain, "publication": new.publication,
        "instance_id": new.instance_id, "web_root": new.web_root, "upstream": new.upstream});
    let node = new.node.clone();
    let op = operations::start(&state, &new.node, kind::CREATE, input, move |s| {
        create_job(s, node, id)
    })?;
    Ok(accepted(op))
}

async fn create_job(state: AppState, node: String, id: i64) -> JobResult {
    let res = converge(&state, &node, None).await;
    let status = if res.is_ok() { "active" } else { "failed" };
    let conn = state.db.lock().unwrap();
    rdb::set_status(&conn, id, status, Utc::now()).map_err(db_err)?;
    let route = rdb::get(&conn, id).map_err(db_err)?.map(view);
    res.map(|caddy| json!({"route": route, "caddy": caddy}))
}

// ---- list and show ----

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn list(
    State(state): State<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let before = q
        .cursor
        .as_deref()
        .map(|c| {
            decode_cursor(c)?
                .parse::<i64>()
                .map_err(|_| ApiError::validation("invalid cursor"))
        })
        .transpose()?;
    let mut routes = rdb::list(&state.db.lock().unwrap(), before, limit + 1)?;
    let next = if routes.len() > limit {
        routes.truncate(limit);
        routes.last().map(|r| encode_cursor(&r.id.to_string()))
    } else {
        None
    };
    Ok(page(routes.into_iter().map(view).collect::<Vec<_>>(), next))
}

async fn show(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    Ok(data(view(find(&state, &id)?)))
}

// ---- destroy ----

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct DestroyBody {
    #[serde(default)]
    force: bool,
}

async fn destroy(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<DestroyBody>>,
) -> ApiResult<Response> {
    let force = body.is_some_and(|Json(b)| b.force);
    let route = find(&state, &id)?;
    if route.status == "removing" {
        return Err(ApiError::conflict(
            "route.publication_held",
            format!("route {} is already being removed", route.id),
        ));
    }
    // Forced on an unavailable node: the record goes now; the node's next converge drops the site.
    let contact = match serving_node(&state, &route.node) {
        Ok(_) => true,
        Err(e) if force && e.code == "route.executor_unavailable" => false,
        Err(e) => return Err(e),
    };
    let previous = route.status.clone();
    rdb::set_status(&state.db.lock().unwrap(), route.id, "removing", Utc::now())?;
    let input = json!({"route_id": route.id, "domain": route.domain, "force": force});
    let node = route.node.clone();
    let op = operations::start(&state, &route.node, kind::DESTROY, input, move |s| {
        destroy_job(s, node, route.id, previous, contact)
    })?;
    Ok(accepted(op))
}

async fn destroy_job(
    state: AppState,
    node: String,
    id: i64,
    previous: String,
    contact: bool,
) -> JobResult {
    let res = if contact {
        converge(&state, &node, None).await
    } else {
        Ok(json!({"contacted": false}))
    };
    let conn = state.db.lock().unwrap();
    match &res {
        Ok(_) => rdb::delete(&conn, id).map_err(db_err)?,
        Err(_) => rdb::set_status(&conn, id, &previous, Utc::now()).map_err(db_err)?,
    }
    res.map(|caddy| json!({"route_id": id, "caddy": caddy}))
}

// ---- target ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetBody {
    instance_id: i64,
}

async fn target_set(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<TargetBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let route = find(&state, &id)?;
    let target = rdb::instance_target(&state.db.lock().unwrap(), body.instance_id)?
        .ok_or_else(|| ApiError::not_found(format!("instance {} not found", body.instance_id)))?;
    check_target(&state, &route, &target)?;
    serving_node(&state, &route.node)?;
    let input = json!({"route_id": route.id, "instance_id": target.id});
    let node = route.node.clone();
    let unchanged = route.instance_id == Some(target.id);
    let op = operations::start(&state, &route.node, kind::TARGET_SET, input, move |s| {
        target_job(s, node, route.id, target.id, unchanged)
    })?;
    Ok(accepted(op))
}

/// The target must be an active Instance of the Route's Project on the Route's node.
fn check_target(state: &AppState, route: &Route, target: &rdb::InstanceTarget) -> ApiResult<()> {
    let Some(current) = route.instance_id else {
        return Err(ApiError::conflict(
            "route.target_conflict",
            "a custom proxy Route has no Instance target",
        ));
    };
    let current = rdb::instance_target(&state.db.lock().unwrap(), current)?;
    if current.is_some_and(|c| c.project_id != target.project_id) {
        return Err(ApiError::conflict(
            "route.target_app_conflict",
            format!("instance {} belongs to another Project", target.id),
        ));
    }
    if !target.active {
        return Err(ApiError::conflict(
            "route.target_inactive",
            format!("instance {} is not active", target.id),
        ));
    }
    if target.node != route.node {
        return Err(ApiError::conflict(
            "route.target_conflict",
            format!("instance {} runs on another node", target.id),
        ));
    }
    Ok(())
}

async fn target_job(
    state: AppState,
    node: String,
    id: i64,
    instance_id: i64,
    unchanged: bool,
) -> JobResult {
    if unchanged {
        return Ok(json!({"route_id": id, "changed": false}));
    }
    let caddy = converge(&state, &node, Some((id, instance_id))).await?;
    rdb::set_instance(&state.db.lock().unwrap(), id, instance_id, Utc::now()).map_err(db_err)?;
    Ok(json!({"route_id": id, "changed": true, "caddy": caddy}))
}

// ---- converge ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConvergeBody {
    node: String,
}

/// Renders a node's Routes again (Orbit's `orbit:caddy-build NODE`), for example after a failure.
async fn converge_node(
    State(state): State<AppState>,
    body: Result<Json<ConvergeBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    serving_node(&state, &body.node)?;
    let node = body.node.clone();
    let op = operations::start(
        &state,
        &body.node,
        kind::CADDY_CONVERGE,
        json!({"node": body.node}),
        move |s| async move { converge(&s, &node, None).await },
    )?;
    Ok(accepted(op))
}

/// The site the agent renders for one Route.
pub fn site(r: &Route) -> Result<Value, String> {
    match &r.upstream {
        Some(upstream) => Ok(json!({
            "id": r.id, "domain": r.domain, "publication": r.publication, "upstream": upstream,
        })),
        None => Err(format!(
            "route {} serves an Instance; app Routes are rendered once Instances exist",
            r.id
        )),
    }
}

/// Sends the node every Route it serves; `retarget` points one Route at another Instance.
async fn converge(state: &AppState, node: &str, retarget: Option<(i64, i64)>) -> JobResult {
    let sites = {
        let conn = state.db.lock().unwrap();
        let mut routes = rdb::served_on(&conn, node).map_err(db_err)?;
        if let Some((id, instance)) = retarget {
            for r in routes.iter_mut().filter(|r| r.id == id) {
                r.instance_id = Some(instance);
            }
        }
        routes.iter().map(site).collect::<Result<Vec<_>, _>>()?
    };
    operations::send_action(
        state,
        node,
        action::ROUTE_CADDY_CONVERGE,
        json!({"sites": sites}),
    )
    .await
}

fn db_err(err: rusqlite::Error) -> String {
    tracing::error!(%err, "database error in route operation");
    "database error".into()
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use super::*;
    use crate::api::tests::{call, state};

    #[test]
    fn domains_are_normalized_hostnames() {
        assert_eq!(
            normalize_domain(" Docs.Check.Orbit ").as_deref(),
            Some("docs.check.orbit")
        );
        assert_eq!(normalize_domain("*.a.orbit").as_deref(), Some("*.a.orbit"));
        for bad in [
            "",
            "a..orbit",
            "-a.orbit",
            "a b.orbit",
            "a.orbit{",
            "a/b.orbit",
            "a.*.orbit",
        ] {
            assert!(normalize_domain(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn upstreams_are_plain_http_urls() {
        for ok in [
            "http://127.0.0.1:8081",
            "https://example.com",
            "http://[::1]:9000",
            "http://app.internal:80/",
        ] {
            assert!(valid_upstream(ok), "{ok}");
        }
        for bad in [
            "127.0.0.1:80",
            "ftp://a",
            "http://",
            "http://a:0",
            "http://a:99999",
            "http://a b",
            "http://a}\nrespond 200",
            "http://a/path",
            "http://[zz]:1",
            "http://[::1]x",
        ] {
            assert!(!valid_upstream(bad), "{bad:?}");
        }
    }

    #[test]
    fn web_roots_stay_inside_the_checkout() {
        assert!(valid_web_root("docs/public"));
        for bad in ["", ".", "/abs", "a/../b", "a/", "a//b", "a b"] {
            assert!(!valid_web_root(bad), "{bad:?}");
        }
    }

    fn proxy(domain: &str) -> Value {
        json!({"domain": domain, "node": "web", "upstream": "http://127.0.0.1:9000"})
    }

    fn web_node(s: &AppState, role: &str, online: bool) {
        let conn = s.db.lock().unwrap();
        db::insert_node(&conn, "web", "h", &[role.into()], Utc::now()).unwrap();
        db::set_role(&conn, "web", role, "active", Utc::now()).unwrap();
        if online {
            db::record_heartbeat(&conn, "web", "0.1.0", Utc::now()).unwrap();
        }
    }

    async fn post_route(s: &AppState, body: Value) -> (StatusCode, Value) {
        call(s, Method::POST, "/api/v1/routes", Some(body)).await
    }

    #[tokio::test]
    async fn create_validates_the_body() {
        let s = state().await;
        let x = "http://x";
        for (body, code) in [
            (
                json!({"domain": "a.example.com", "node": "web", "upstream": x}),
                "validation_failed",
            ),
            (
                json!({"domain": "a.orbit", "node": "web", "upstream": "x"}),
                "route.upstream_invalid",
            ),
            (
                json!({"domain": "a.orbit", "node": "web"}),
                "validation_failed",
            ),
            (
                json!({"domain": "a.orbit", "upstream": x}),
                "validation_failed",
            ),
            (
                json!({"domain": "a.orbit", "instance_id": 1, "node": "web"}),
                "validation_failed",
            ),
            (
                json!({"domain": "a.orbit", "node": "web", "upstream": x, "web_root": "p"}),
                "validation_failed",
            ),
            (
                json!({"domain": "a.orbit", "process_id": 1}),
                "validation_failed",
            ),
            (
                json!({"domain": "a.orbit", "publication": "open", "node": "web", "upstream": x}),
                "validation_failed",
            ),
            (
                json!({"domain": "a.orbit", "extra": 1}),
                "validation_failed",
            ),
        ] {
            let (status, res) = post_route(&s, body.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(res["error"]["code"], code, "{body}");
        }
        // A public Route may use any domain; this one stops later, at the unknown node.
        let (status, _) = post_route(
            &s,
            json!({"domain": "a.example.com", "publication": "public", "node": "web", "upstream": x}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // An app Route's Instance must exist.
        let (status, res) = post_route(&s, json!({"domain": "a.orbit", "instance_id": 7})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(res["error"]["message"], "instance 7 not found");
    }

    #[tokio::test]
    async fn create_needs_an_online_node_with_caddy() {
        let s = state().await;
        web_node(&s, "database", true);
        let (status, res) = post_route(&s, proxy("a.orbit")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.executor_unavailable");

        let s = state().await;
        web_node(&s, "app-dev", false);
        let (_, res) = post_route(&s, proxy("a.orbit")).await;
        assert_eq!(res["error"]["message"], "node web is offline");
    }

    #[tokio::test]
    async fn create_records_a_pending_route_and_refuses_a_taken_domain() {
        let s = state().await;
        web_node(&s, "app-dev", true);
        let (status, res) = post_route(&s, proxy("A.Orbit")).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "route.create");
        assert_eq!(res["data"]["input"]["domain"], "a.orbit");

        let (status, res) = post_route(&s, proxy("a.orbit")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.publication_held");

        // The converge waits on NATS, which is down here; the Route stays pending meanwhile.
        let (_, r) = call(&s, Method::GET, "/api/v1/routes/1", None).await;
        assert_eq!(r["data"]["status"], "pending");
        assert_eq!(r["data"]["targets"], json!([]));
        assert_eq!(r["data"]["upstream"], "http://127.0.0.1:9000");

        // Without the running change, a taken domain is refused.
        let s2 = state().await;
        web_node(&s2, "app-dev", true);
        rdb::insert(
            &s2.db.lock().unwrap(),
            &NewRoute {
                domain: "a.orbit".into(),
                publication: "private".into(),
                node: "web".into(),
                instance_id: None,
                web_root: None,
                upstream: None,
            },
            Utc::now(),
        )
        .unwrap();
        let (status, res) = post_route(&s2, proxy("a.orbit")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.target_conflict");

        let (_, list) = call(&s, Method::GET, "/api/v1/routes", None).await;
        assert_eq!(list["data"][0]["domain"], "a.orbit");
        let (status, _) = call(&s, Method::GET, "/api/v1/routes/nope", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn destroy_with_force_deletes_a_route_on_an_offline_node() {
        let s = state().await;
        web_node(&s, "app-dev", false);
        let id = rdb::insert(
            &s.db.lock().unwrap(),
            &NewRoute {
                domain: "a.orbit".into(),
                publication: "private".into(),
                node: "web".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://127.0.0.1:1".into()),
            },
            Utc::now(),
        )
        .unwrap()
        .unwrap();
        let uri = format!("/api/v1/routes/{id}");
        let (status, res) = call(&s, Method::DELETE, &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.executor_unavailable");
        let (status, _) = call(&s, Method::DELETE, &uri, Some(json!({"force": true}))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        for _ in 0..100 {
            if rdb::get(&s.db.lock().unwrap(), id).unwrap().is_none() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("route was not deleted");
    }

    #[tokio::test]
    async fn target_set_needs_an_instance() {
        let s = state().await;
        let (status, _) = call(
            &s,
            Method::PUT,
            "/api/v1/routes/1/target",
            Some(json!({"instance_id": 3})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn sites_carry_what_the_agent_renders() {
        let mut r = Route {
            id: 4,
            domain: "a.orbit".into(),
            publication: "private".into(),
            node: "web".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:9000".into()),
            status: "active".into(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        assert_eq!(
            site(&r).unwrap(),
            json!({"id": 4, "domain": "a.orbit", "publication": "private", "upstream": "http://127.0.0.1:9000"})
        );
        r.upstream = None;
        r.instance_id = Some(1);
        assert!(site(&r).is_err());
    }
}
