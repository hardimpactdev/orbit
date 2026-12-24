//! `instance:resolve` through the Gateway's real router: the admission middleware, HTTP dispatch ahead of the numeric
//! Instance routes, the read-only MCP tool, and Activity. Every fixture is synthetic and in memory; no node answers.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_hub_operations::{InstanceResolution, instance_resolve};
use orbit_hub_shared_operations::Reply;
use serde_json::{Value, json};

use super::tests::{GatewayRequests, SERVING_NODE, instance_on, operation_count};
use crate::db::{self, activities, instances as idb, routes as rdb};

const ADMIN_IP: [u8; 4] = [10, 44, 0, 31];
const ADMIN: &str = "admin";
const DEV_PEER_IP: [u8; 4] = [10, 44, 0, 32];
const DEV_PEER: &str = "dev-peer";
const NO_GRANT_IP: [u8; 4] = [10, 44, 0, 33];
const STRANGER_IP: [u8; 4] = [192, 0, 2, 41];

async fn peer(node: &str, ip: &str, grants: &[&str]) {
    let now = Utc::now();
    assert!(
        db::access::insert_operator_node(node, ip, "macos", now)
            .await
            .unwrap()
    );
    for grant in grants {
        assert!(db::access::add_grant(node, grant, now).await.unwrap());
    }
}

/// An active Instance on `dev` behind `ludix.test`, an asleep one behind `treadmill-website.test`, and the peers.
async fn fixture() -> (i64, i64) {
    super::tests::record_serving().await;
    db::insert_node("dev", "10.0.0.9", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    peer(ADMIN, "10.44.0.31", &[SERVING_NODE]).await;
    peer(DEV_PEER, "10.44.0.32", &["dev"]).await;
    peer("no-grant", "10.44.0.33", &[]).await;
    let mut ids = Vec::new();
    for (slug, domain) in [
        ("ludix", "ludix.test"),
        ("treadmill", "treadmill-website.test"),
    ] {
        let id = instance_on("dev", slug, "laravel-app", idb::status::ACTIVE).await;
        let route = rdb::insert(
            &rdb::NewRoute {
                domain: domain.into(),
                publication: "private".into(),
                node: "dev".into(),
                instance_id: Some(id),
                web_root: None,
                upstream: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route, "active", Utc::now()).await.unwrap();
        ids.push(id);
    }
    idb::set_power(ids[1], idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    (ids[0], ids[1])
}

struct Http {
    status: StatusCode,
    json: Value,
    bytes: Vec<u8>,
    request_id: String,
}

async fn get(app: &Application, uri: &str, ip: [u8; 4], headers: &[(&str, &str)]) -> Http {
    let mut request = app.request(Method::GET, uri).with_ip(ip);
    for (name, value) in headers {
        request = request.header(name, *value);
    }
    let response = request.await;
    let text = response.text();
    Http {
        status: response.status(),
        request_id: response
            .header(super::audit::REQUEST_ID_HEADER)
            .expect("every answer carries its request ID")
            .to_owned(),
        json: serde_json::from_str(&text).unwrap_or(Value::Null),
        bytes: text.into_bytes(),
    }
}

fn uri(domain: &str) -> String {
    format!("/api/v1/instances/resolve?domain={domain}")
}

async fn tool_call(app: &Application, ip: [u8; 4], arguments: Value) -> (bool, Value) {
    let reply: Value = app
        .post("/mcp")
        .with_ip(ip)
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                     "params": {"name": "instance-resolve", "arguments": arguments}}))
        .await
        .json();
    let result = &reply["result"];
    (
        result["isError"]
            .as_bool()
            .unwrap_or_else(|| panic!("a tool result: {reply}")),
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap(),
    )
}

/// The registered route is the definition's, ahead of `instance:show`, an audited read and a read-only MCP tool with
/// one required argument.
#[laravel::test(app = crate::app::testing_mcp)]
async fn resolve_is_registered_as_defined_and_listed_read_only(app: Application) {
    let catalogue = crate::api::catalogue();
    let registered = catalogue
        .iter()
        .find(|op| op.name == instance_resolve::OPERATION.name)
        .expect("instance:resolve is registered");
    assert_eq!(
        (registered.method.as_str(), registered.path.as_str()),
        ("GET", "/api/v1/instances/resolve")
    );
    assert!(registered.tool && registered.audit && registered.extension.is_none());
    let position = |name: &str| catalogue.iter().position(|op| op.name == name).unwrap();
    assert!(position("instance:resolve") < position("instance:show"));
    assert_eq!(
        crate::access::scope(&Method::GET, "/api/v1/instances/resolve", &[]),
        crate::access::Scope::Collection
    );

    super::tests::record_serving().await;
    peer(ADMIN, "10.44.0.31", &[SERVING_NODE]).await;
    let reply: Value = app
        .post("/mcp")
        .with_ip(ADMIN_IP)
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
        .await
        .json();
    let tool = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "instance-resolve")
        .expect("listed");
    assert_eq!(tool["inputSchema"]["required"], json!(["domain"]), "{tool}");
    assert_eq!(
        tool["inputSchema"]["properties"]["domain"]["type"],
        "string"
    );
    assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    assert_eq!(
        tool["annotations"],
        json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false})
    );
}

/// HTTP dispatch: the frozen answer Desktop reads, the shared decoder's reading, the same 404 for a miss and a
/// sleeping Instance that stays asleep. MCP answers the same.
#[laravel::test(app = crate::app::testing_mcp)]
async fn resolve_answers_alike_over_http_and_mcp(app: Application) {
    let (ludix, asleep) = fixture().await;
    for (host, id) in [("ludix.test", ludix), ("treadmill-website.test", asleep)] {
        let answer = get(&app, &uri(host), DEV_PEER_IP, &[]).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json);
        // Desktop's frozen shape, read as plain JSON: `data.instance_id`, no `node_id` or other field.
        assert_eq!(answer.json, json!({"data": {"instance_id": id}}));
        assert_eq!(
            instance_resolve::decode(200, &answer.bytes).unwrap(),
            Reply::Answer(InstanceResolution { instance_id: id })
        );
        let (error, text) = tool_call(&app, ADMIN_IP, json!({"domain": host})).await;
        assert!(!error, "{text}");
        assert_eq!(text, answer.json);
    }
    assert_eq!(
        idb::get(asleep).await.unwrap().unwrap().power,
        idb::power::ASLEEP
    );

    let miss = get(&app, &uri("unserved.test"), DEV_PEER_IP, &[]).await;
    assert_eq!(miss.status, StatusCode::NOT_FOUND, "{}", miss.json);
    assert!(matches!(
        instance_resolve::decode(404, &miss.bytes),
        Ok(Reply::Refusal(code, _)) if *code == orbit_hub_shared_operations::NOT_FOUND
    ));
    let (error, text) = tool_call(&app, ADMIN_IP, json!({"domain": "unserved.test"})).await;
    assert!(error);
    assert_eq!(
        (&text["status"], &text["error"]),
        (&json!(404), &miss.json["error"])
    );

    let invalid = get(&app, &uri("not_a_host"), DEV_PEER_IP, &[]).await;
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(invalid.json["error"]["code"], "validation.failed");
    let (error, text) = tool_call(&app, ADMIN_IP, json!({"domain": "not_a_host"})).await;
    assert!(error);
    assert_eq!(text["error"]["code"], "validation.failed");
    assert_eq!(operation_count().await, 0, "no Operation, no wake");
}

/// The ordinary admission refusals stay on and come before `domain` is read.
#[laravel::test(app = crate::app::testing_mcp)]
async fn admission_refuses_before_the_lookup(app: Application) {
    fixture().await;
    let stranger = get(&app, &uri("ludix.test"), STRANGER_IP, &[]).await;
    assert_eq!(
        (stranger.status, stranger.json["error"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("peer.identity_unknown"))
    );
    let none = get(&app, &uri("ludix.test"), NO_GRANT_IP, &[]).await;
    assert_eq!(
        (none.status, none.json["error"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("node_access.required"))
    );
    // The refusal does not depend on `domain`: a malformed one is refused the same.
    let malformed = get(&app, &uri("x"), NO_GRANT_IP, &[]).await;
    assert_eq!(malformed.json["error"]["code"], "node_access.required");
    let cross = get(
        &app,
        &uri("ludix.test"),
        DEV_PEER_IP,
        &[
            ("sec-fetch-site", "cross-site"),
            ("origin", "https://evil.test"),
        ],
    )
    .await;
    assert_eq!(
        (cross.status, cross.json["error"]["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("peer.origin_forbidden"))
    );
}

/// Activity: the literal path and no host anywhere; one successful read per 60 seconds per command, caller IP and path,
/// across domains, found with `include_reads=true`; every refusal recorded with its code.
#[laravel::test(app = crate::app::testing_mcp)]
async fn activity_samples_successes_across_domains_and_keeps_no_host(app: Application) {
    let (ludix, asleep) = fixture().await;
    let first = get(&app, &uri("ludix.test"), DEV_PEER_IP, &[]).await;
    assert_eq!(first.json, json!({"data": {"instance_id": ludix}}));
    let second = get(&app, &uri("treadmill-website.test"), DEV_PEER_IP, &[]).await;
    assert_eq!(second.json, json!({"data": {"instance_id": asleep}}));
    let miss = get(&app, &uri("unserved.test"), DEV_PEER_IP, &[]).await;
    assert_eq!(miss.status, StatusCode::NOT_FOUND);
    let invalid = get(&app, &uri("bad_host.test"), DEV_PEER_IP, &[]).await;
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);

    let rows = activities::list(
        &activities::Filter {
            command: Some("instance:resolve"),
            caller_node: Some(DEV_PEER),
            include_reads: true,
            ..activities::Filter::default()
        },
        10,
    )
    .await
    .unwrap();
    let mut seen: Vec<(&str, Option<&str>, &str)> = rows
        .iter()
        .map(|row| {
            (
                row.status.as_str(),
                row.error_code.as_deref(),
                row.request_id.as_str(),
            )
        })
        .collect();
    seen.reverse();
    assert_eq!(
        seen,
        [
            ("succeeded", None, first.request_id.as_str()),
            ("failed", Some("not_found"), miss.request_id.as_str()),
            (
                "failed",
                Some("validation.failed"),
                invalid.request_id.as_str()
            ),
        ],
        "the second success shares the first's sample window"
    );
    for row in &rows {
        assert_eq!(row.properties["method"], "GET");
        assert_eq!(row.properties["path"], "/api/v1/instances/resolve");
        assert_eq!(row.properties["query"], json!({}));
        let stored = serde_json::to_string(&(&row.properties, &row.message)).unwrap();
        for host in ["ludix", "treadmill", "unserved", "bad_host"] {
            assert!(!stored.contains(host), "{stored}");
        }
    }

    // The same read through the API, as an owner checks it.
    let listed = get(
        &app,
        &format!(
            "/api/v1/activities?include_reads=true&caller_node={DEV_PEER}&command=instance:resolve&status=succeeded&request_id={}",
            first.request_id
        ),
        ADMIN_IP,
        &[],
    )
    .await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.json);
    let found = listed.json["data"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{}", listed.json);
    let shown = get(
        &app,
        &format!("/api/v1/activities/{}", found[0]["id"]),
        ADMIN_IP,
        &[],
    )
    .await;
    assert_eq!(shown.status, StatusCode::OK, "{}", shown.json);
    assert_eq!(
        shown.json["data"]["properties"]["path"],
        "/api/v1/instances/resolve"
    );
    assert!(!shown.json.to_string().contains("ludix"), "{}", shown.json);
}

async fn resolve_target(app: &Application, ip: [u8; 4], body: Value) -> Http {
    let response = app
        .request(Method::POST, "/api/v1/annotations/resolve-target")
        .with_ip(ip)
        .json(body)
        .await;
    let text = response.text();
    Http {
        status: response.status(),
        request_id: response
            .header(super::audit::REQUEST_ID_HEADER)
            .expect("every answer carries its request ID")
            .to_owned(),
        json: serde_json::from_str(&text).unwrap_or(Value::Null),
        bytes: text.into_bytes(),
    }
}

/// `annotation:resolve-target` through the real router: an HTTP-only POST, admitted for any caller with a grant (the
/// handler then decides per Project and Instance), refused without one, and recorded in Activity with no origin, input
/// or target.
#[laravel::test(app = crate::app::testing_mcp)]
async fn annotation_resolve_target_is_http_only_and_its_activity_names_nothing(app: Application) {
    let (ludix, _) = fixture().await;
    let registered = crate::api::catalogue()
        .iter()
        .find(|op| op.name == "annotation:resolve-target")
        .expect("annotation:resolve-target is registered");
    assert_eq!(
        (registered.method.as_str(), registered.path.as_str()),
        ("POST", "/api/v1/annotations/resolve-target")
    );
    assert!(!registered.tool && registered.audit && registered.extension.is_none());
    let tools: Value = app
        .post("/mcp")
        .with_ip(ADMIN_IP)
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .await
        .json();
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .expect("the tool list")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"instance-resolve"), "{names:?}");
    assert!(
        !names.iter().any(|name| name.contains("resolve-target")),
        "no MCP tool: {names:?}"
    );

    let body = |host: &str| json!({"origin": format!("https://{host}"), "surface": "chrome"});
    let ok = resolve_target(&app, DEV_PEER_IP, body("ludix.test")).await;
    assert_eq!(ok.status, StatusCode::OK);
    assert_eq!(ok.json["data"]["outcome"], "resolved");
    assert_eq!(ok.json["data"]["target"]["instance_id"], ludix);
    let miss = resolve_target(&app, DEV_PEER_IP, body("unserved.test")).await;
    assert_eq!(miss.json, json!({"data": {"outcome": "unresolved"}}));
    let invalid = resolve_target(&app, DEV_PEER_IP, body("bad_host.test")).await;
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);
    // No grant at all, or no peer: admission refuses before the lookup, alike for a served and an unserved host.
    for ip in [NO_GRANT_IP, STRANGER_IP] {
        let served = resolve_target(&app, ip, body("ludix.test")).await;
        let unserved = resolve_target(&app, ip, body("unserved.test")).await;
        assert!(served.status.is_client_error(), "{}", served.json);
        assert_eq!(
            (served.status, &served.json["error"]["code"]),
            (unserved.status, &unserved.json["error"]["code"])
        );
        let text = String::from_utf8(served.bytes).unwrap();
        assert!(
            !text.contains("ludix") && !text.contains(&ludix.to_string()),
            "{text}"
        );
    }

    let rows = activities::list(
        &activities::Filter {
            command: Some("annotation:resolve-target"),
            include_reads: true,
            ..activities::Filter::default()
        },
        20,
    )
    .await
    .unwrap();
    let requests: Vec<&str> = rows.iter().map(|row| row.request_id.as_str()).collect();
    for sent in [&ok, &miss, &invalid] {
        assert!(requests.contains(&sent.request_id.as_str()));
    }
    for row in &rows {
        assert_eq!(row.properties["path"], "/api/v1/annotations/resolve-target");
        assert!(row.properties["input"].is_null(), "{:?}", row.properties);
        assert!(row.target_id.is_none() && row.target_type.is_none());
        let stored = serde_json::to_string(&(&row.properties, &row.message)).unwrap();
        for secret in ["ludix", "unserved", "bad_host", "https://"] {
            assert!(!stored.contains(secret), "{stored}");
        }
    }
}

/// An admin request through the real router, expecting `expected`, answering the JSON body.
async fn admin(app: &Application, method: Method, uri: &str, body: Value) -> Value {
    let response = app.request(method, uri).with_ip(ADMIN_IP).json(body).await;
    let status = response.status();
    let json: Value = response.json();
    assert!(status.is_success(), "{uri}: {status} {json}");
    json
}

/// Writes the `panels` section of the `home` Conn profile as a Gateway admin, at its current version.
async fn set_panels(app: &Application, items: Value) {
    let shown = admin(
        app,
        Method::GET,
        "/api/v1/conn/profiles/home/settings",
        Value::Null,
    )
    .await;
    let version = shown["data"]["sections"]["panels"]["version"]
        .as_i64()
        .unwrap_or(0);
    admin(
        app,
        Method::PATCH,
        "/api/v1/conn/profiles/home/settings",
        json!({"sections": {"panels": {"version": version, "value": {"schema": 2, "items": items}}}}),
    )
    .await;
}

async fn rename_project(id: i64, slug: &str) {
    db::sql("UPDATE projects SET slug = ?2 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .bind(slug.to_owned())
        .update()
        .await
        .unwrap();
}

/// A registered Conn panel resolves to the Project its current registration names, for the node whose profile
/// registers it: valid with or without `orbitProjectId`, `stale` against another remembered Project, `unauthorized`
/// for a bound node without Project access, and `unresolved` or `ambiguous` once the registration is removed, names
/// no Project, or names two. A sleeping Instance stays asleep.
#[laravel::test(app = crate::app::testing_mcp)]
async fn annotation_resolve_target_checks_the_current_registered_panel(app: Application) {
    let (ludix, treadmill) = fixture().await;
    let ludix_project = idb::get(ludix).await.unwrap().unwrap().project_id;
    let treadmill_project = idb::get(treadmill).await.unwrap().unwrap().project_id;
    db::insert_node("edge", "10.0.0.12", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    peer("edge-peer", "10.44.0.34", &["edge"]).await;
    const EDGE_PEER_IP: [u8; 4] = [10, 44, 0, 34];
    let panel = |ip: [u8; 4], id: &str, expected: Option<Value>| {
        let mut body = json!({"surface": "conn_panel", "panel_id": id});
        if let Some(expected) = expected {
            body["expected_target"] = expected;
        }
        let app = &app;
        async move {
            let answer = resolve_target(app, ip, body).await;
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.json);
            answer.json["data"].clone()
        }
    };
    let project_only = |project: i64| {
        json!({"outcome": "resolved",
            "target": {"project_id": project, "instance_id": null, "route": "panel"}})
    };
    let bare = |outcome: &str| json!({"outcome": outcome});

    // The conn extension is off: no panel is registered.
    assert_eq!(panel(DEV_PEER_IP, "ludix", None).await, bare("unresolved"));

    admin(
        &app,
        Method::POST,
        "/api/v1/extensions/conn/enable",
        Value::Null,
    )
    .await;
    let profile = admin(
        &app,
        Method::POST,
        "/api/v1/conn/profiles",
        json!({"name": "home"}),
    )
    .await;
    let profile = profile["data"]["id"].clone();
    for node in [DEV_PEER, "edge-peer"] {
        admin(
            &app,
            Method::PUT,
            "/api/v1/conn/me/profile",
            json!({"profile_id": profile, "node": node}),
        )
        .await;
    }
    set_panels(
        &app,
        json!([
            {"id": "ludix", "driver": "orbit", "name": "Ludix", "orbitProject": "ludix",
             "orbitProjectId": ludix_project, "url": "https://ludix.test/"},
            {"id": "treadmill", "driver": "orbit", "name": "Treadmill", "orbitProject": "treadmill",
             "url": "https://treadmill-website.test/"},
        ]),
    )
    .await;
    let before = idb::get(treadmill).await.unwrap().unwrap();

    assert_eq!(
        panel(DEV_PEER_IP, "ludix", None).await,
        project_only(ludix_project)
    );
    assert_eq!(
        panel(
            DEV_PEER_IP,
            "treadmill",
            Some(json!({"project_id": treadmill_project}))
        )
        .await,
        project_only(treadmill_project)
    );
    let secrets = [
        ludix_project.to_string(),
        treadmill_project.to_string(),
        ludix.to_string(),
    ];
    let quiet = |data: &Value, outcome: &str| {
        assert_eq!(*data, bare(outcome));
        for secret in &secrets {
            assert!(!data.to_string().contains(secret.as_str()), "{data}");
        }
    };
    // Another remembered Project, or a remembered Instance, is stale.
    quiet(
        &panel(
            DEV_PEER_IP,
            "ludix",
            Some(json!({"project_id": treadmill_project})),
        )
        .await,
        "stale",
    );
    quiet(
        &panel(
            DEV_PEER_IP,
            "ludix",
            Some(json!({"project_id": ludix_project, "instance_id": ludix})),
        )
        .await,
        "stale",
    );
    // An unknown panel, such as a former built-in one, registers nothing.
    for id in ["files", "absent"] {
        quiet(&panel(DEV_PEER_IP, id, None).await, "unresolved");
    }
    // The edge peer shares the registration but has no access to the Projects; a forged binding never helps.
    for expected in [None, Some(json!({"project_id": ludix_project}))] {
        quiet(
            &panel(EDGE_PEER_IP, "ludix", expected).await,
            "unauthorized",
        );
    }
    // The admin is not bound to the profile, so the panel is not registered for it.
    quiet(&panel(ADMIN_IP, "ludix", None).await, "unresolved");

    // The slug now names another Project than `orbitProjectId`: two Projects could answer.
    rename_project(ludix_project, "ludix-old").await;
    quiet(&panel(DEV_PEER_IP, "ludix", None).await, "unresolved");
    rename_project(treadmill_project, "ludix").await;
    quiet(&panel(DEV_PEER_IP, "ludix", None).await, "ambiguous");
    rename_project(treadmill_project, "treadmill").await;
    rename_project(ludix_project, "ludix").await;
    assert_eq!(
        panel(DEV_PEER_IP, "ludix", None).await,
        project_only(ludix_project)
    );

    // Removing the panel ends its registration at the next read.
    set_panels(
        &app,
        json!([{"id": "treadmill", "driver": "orbit", "name": "Treadmill", "orbitProject": "treadmill",
            "url": "https://treadmill-website.test/"}]),
    )
    .await;
    quiet(&panel(DEV_PEER_IP, "ludix", None).await, "unresolved");
    // So does turning the extension off.
    admin(
        &app,
        Method::POST,
        "/api/v1/extensions/conn/disable",
        Value::Null,
    )
    .await;
    quiet(&panel(DEV_PEER_IP, "treadmill", None).await, "unresolved");

    assert_eq!(idb::get(treadmill).await.unwrap().unwrap(), before);
    assert_eq!(operation_count().await, 0, "no Operation started");
}
