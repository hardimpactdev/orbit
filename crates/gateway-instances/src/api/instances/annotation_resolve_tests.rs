//! `annotation:resolve-target` over HTTP against the Instance routes and an in-memory database: both browser surfaces
//! and native apps, every typed outcome, direct and single-hop public-proxy targets, Project-only external-domain and
//! bundle-ID targets, the access rules read now, and no leak of an inaccessible ID, an upstream or a candidate in any
//! answer other than `resolved`. Registered Conn panels and Activity are proven through the Gateway's full router, with
//! the conn extension, in `orbit-gateway` (`resolve_tests.rs`).

use axum::http::StatusCode;
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{GatewayRequests, instance_on, operation_count};
use crate::db::{
    self,
    instances::{self as idb, power, status},
    projects::{self as pdb, ProjectTarget},
    routes::{self as rdb, NewRoute},
};

const URI: &str = "/api/v1/annotations/resolve-target";
const PEER_IP: [u8; 4] = [10, 44, 0, 21];
const PEER: &str = "peer";
const SURFACES: [&str; 2] = ["chrome", "commander_browser"];

async fn post(app: &Application, body: Value, ip: Option<[u8; 4]>) -> (StatusCode, Value) {
    let mut request = app.post(URI).json(body);
    if let Some(ip) = ip {
        request = request.with_ip(ip);
    }
    let response = request.await;
    let text = response.text();
    (
        response.status(),
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("JSON body: {text}")),
    )
}

/// Resolves `host` from `surface`, expecting a 200, and answers `data`.
async fn resolve(
    app: &Application,
    host: &str,
    surface: &str,
    expected: Option<Value>,
    ip: Option<[u8; 4]>,
) -> Value {
    let mut body = json!({"origin": format!("https://{host}"), "surface": surface});
    if let Some(expected) = expected {
        body["expected_target"] = expected;
    }
    let (code, reply) = post(app, body, ip).await;
    assert_eq!(code, StatusCode::OK, "{host}: {reply}");
    reply["data"].clone()
}

fn bare(outcome: &str) -> Value {
    json!({"outcome": outcome})
}

fn resolved(project_id: i64, instance_id: i64, route: &str) -> Value {
    json!({"outcome": "resolved",
        "target": {"project_id": project_id, "instance_id": instance_id, "route": route}})
}

async fn route_to(
    domain: &str,
    node: &str,
    instance: Option<i64>,
    publication: &str,
    upstream: Option<&str>,
) -> i64 {
    let id = rdb::insert(
        &NewRoute {
            domain: domain.into(),
            publication: publication.into(),
            node: node.into(),
            instance_id: instance,
            web_root: None,
            upstream: upstream.map(str::to_owned),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    rdb::set_status(id, "active", Utc::now()).await.unwrap();
    id
}

async fn fleet() {
    orbit_gateway_test_support::record_serving().await;
    for (node, host) in [
        ("dev", "10.0.0.9"),
        ("work", "10.0.0.10"),
        ("other", "10.0.0.11"),
        ("edge", "10.0.0.12"),
    ] {
        db::insert_node(node, host, &["app-dev".into()], Utc::now())
            .await
            .unwrap();
    }
}

/// An active `laravel-app` Instance on `dev` served by `domain`: its Project ID and Instance ID.
async fn served_instance(slug: &str, domain: &str) -> (i64, i64) {
    let id = instance_on("dev", slug, "laravel-app", status::ACTIVE).await;
    route_to(domain, "dev", Some(id), "private", None).await;
    (idb::get(id).await.unwrap().unwrap().project_id, id)
}

async fn peer(grants: &[&str]) {
    assert!(
        db::access::insert_operator_node(PEER, "10.44.0.21", "macos", Utc::now())
            .await
            .unwrap()
    );
    for grant in grants {
        assert!(
            db::access::add_grant(PEER, grant, Utc::now())
                .await
                .unwrap()
        );
    }
}

/// A non-`resolved` answer holds the outcome alone: none of the given identifiers or words appears.
fn leaks_nothing(data: &Value, outcome: &str, secrets: &[String]) {
    assert_eq!(*data, bare(outcome));
    let text = data.to_string();
    for secret in secrets {
        assert!(!text.contains(secret.as_str()), "{text} names {secret}");
    }
}

/// Both surfaces resolve a direct managed website and a public proxy in front of it to the same Project and Instance,
/// and only `resolved` carries them.
#[laravel::test(app = crate::app::testing)]
async fn both_surfaces_resolve_direct_and_public_proxy_targets(app: Application) {
    fleet().await;
    let (project, instance) = served_instance("ludix", "ludix.test").await;
    route_to(
        "ludix.example",
        "edge",
        None,
        "public",
        Some("https://ludix.test"),
    )
    .await;
    route_to(
        "www.ludix.example",
        "edge",
        None,
        "public",
        Some("https://ludix.test:443"),
    )
    .await;
    for surface in SURFACES {
        assert_eq!(
            resolve(&app, "ludix.test", surface, None, None).await,
            resolved(project, instance, "direct"),
            "{surface}"
        );
        for proxy in ["ludix.example", "www.ludix.example"] {
            assert_eq!(
                resolve(&app, proxy, surface, None, None).await,
                resolved(project, instance, "public_proxy"),
                "{surface} {proxy}"
            );
        }
        // A matching remembered binding is still `resolved`, with or without its Instance.
        for expected in [
            json!({"project_id": project}),
            json!({"project_id": project, "instance_id": instance}),
        ] {
            assert_eq!(
                resolve(&app, "ludix.example", surface, Some(expected), None).await,
                resolved(project, instance, "public_proxy")
            );
        }
    }
    assert_eq!(operation_count().await, 0);
}

/// Exactly the host: no parent, suffix, child, Instance-name or `instances.domain` guess.
#[laravel::test(app = crate::app::testing)]
async fn only_an_exact_route_binding_resolves(app: Application) {
    fleet().await;
    let (_, instance) = served_instance("treadmill", "treadmill-website.test").await;
    db::sql("UPDATE instances SET domain = 'treadmill.test' WHERE id = ?1")
        .unwrap()
        .bind(instance)
        .update()
        .await
        .unwrap();
    for miss in [
        "treadmill.test",
        "www.treadmill-website.test",
        "website.test",
        "treadmill-website.test.other",
        "default.treadmill-website.test",
    ] {
        for surface in SURFACES {
            leaks_nothing(
                &resolve(&app, miss, surface, None, None).await,
                "unresolved",
                &[instance.to_string()],
            );
        }
    }
}

/// Restricted, webhook, private and HTTP proxies, proxy chains and cycles, a proxy to an unserved Route, Mailpit and
/// unsafe direct Routes are `unresolved` and name nothing.
#[laravel::test(app = crate::app::testing)]
async fn unsupported_routes_are_unresolved(app: Application) {
    fleet().await;
    let (project, instance) = served_instance("site", "site.test").await;
    let public = |domain: &'static str, upstream: &'static str| async move {
        route_to(domain, "edge", None, "public", Some(upstream)).await
    };
    public("front.example", "https://site.test").await;
    public("chain.example", "https://front.example").await;
    public("loop.example", "https://loop.example").await;
    public("a.loop.example", "https://b.loop.example").await;
    public("b.loop.example", "https://a.loop.example").await;
    public("http.example", "http://site.test").await;
    public("port.example", "https://site.test:8443").await;
    public("path.example", "https://site.test/app").await;
    public("creds.example", "https://user:secret@site.test").await;
    public("address.example", "https://10.0.0.9").await;
    public("nowhere.example", "https://unrouted.test").await;
    let restricted = public("restricted.example", "https://site.test").await;
    rdb::restrict_proxy(
        restricted,
        &orbit_proto::ingress::RestrictedProxy::new(vec!["/hooks/*".into()], "site.test".into()),
    )
    .await
    .unwrap();
    let hook = public("hook.example", "https://site.test").await;
    rdb::mark_github_webhook(hook).await.unwrap();
    route_to(
        "private.example",
        "edge",
        None,
        "private",
        Some("https://site.test"),
    )
    .await;
    rdb::insert_mailpit(
        &NewRoute {
            domain: "mail.dev.test".into(),
            publication: "private".into(),
            node: "dev".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:8025".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    // Unsafe direct Routes: a pending Route, a creating Instance, a Route on another node and a package Project.
    let pending = instance_on("dev", "pending", "laravel-app", status::ACTIVE).await;
    let pending_route = rdb::insert(
        &NewRoute {
            domain: "pending.test".into(),
            publication: "private".into(),
            node: "dev".into(),
            instance_id: Some(pending),
            web_root: None,
            upstream: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(pending_route.is_some());
    let creating = instance_on("dev", "creating", "laravel-app", status::CREATING).await;
    route_to("creating.test", "dev", Some(creating), "private", None).await;
    let moved = instance_on("dev", "moved", "laravel-app", status::ACTIVE).await;
    route_to("moved.test", "other", Some(moved), "private", None).await;
    let package = instance_on("dev", "package", "laravel-package", status::ACTIVE).await;
    route_to("package.test", "dev", Some(package), "private", None).await;

    let secrets: Vec<String> = [project, instance, pending, creating, moved, package]
        .iter()
        .map(i64::to_string)
        .chain(["site.test", "upstream", "secret", "10.0.0.9", "candidates"].map(String::from))
        .collect();
    for host in [
        "chain.example",
        "loop.example",
        "a.loop.example",
        "http.example",
        "port.example",
        "path.example",
        "creds.example",
        "address.example",
        "nowhere.example",
        "restricted.example",
        "hook.example",
        "private.example",
        "mail.dev.test",
        "pending.test",
        "creating.test",
        "moved.test",
        "package.test",
        "absent.example",
    ] {
        for surface in SURFACES {
            leaks_nothing(
                &resolve(&app, host, surface, None, None).await,
                "unresolved",
                &secrets,
            );
        }
    }
    assert_eq!(operation_count().await, 0);
}

/// While a Route change runs, two states could answer: `ambiguous`, with no candidate. It resolves once the change ends.
#[laravel::test(app = crate::app::testing)]
async fn a_running_route_change_is_ambiguous(app: Application) {
    fleet().await;
    let (project, instance) = served_instance("moving", "moving.test").await;
    let proxy = route_to(
        "moving.example",
        "edge",
        None,
        "public",
        Some("https://moving.test"),
    )
    .await;
    let op = db::Operation {
        id: uuid::Uuid::new_v4(),
        node: "edge".into(),
        kind: "route.update".into(),
        input: json!({"route_id": proxy, "domain": "moving.example",
            "upstream": "https://elsewhere.test"}),
        status: db::Status::Running,
        result: None,
        error: None,
        error_code: None,
        created_at: Utc::now(),
        finished_at: None,
    };
    db::insert_operation(&op).await.unwrap();
    let secrets = [
        project.to_string(),
        instance.to_string(),
        "elsewhere".into(),
        "moving.test".into(),
    ];
    for surface in SURFACES {
        leaks_nothing(
            &resolve(&app, "moving.example", surface, None, None).await,
            "ambiguous",
            &secrets,
        );
    }
    // The direct Route is untouched by the proxy's change.
    assert_eq!(
        resolve(&app, "moving.test", "chrome", None, None).await,
        resolved(project, instance, "direct")
    );
    db::sql("UPDATE operations SET status = 'succeeded'")
        .unwrap()
        .update()
        .await
        .unwrap();
    assert_eq!(
        resolve(&app, "moving.example", "chrome", None, None).await,
        resolved(project, instance, "public_proxy")
    );
}

/// An authorized target that no longer matches the remembered binding is `stale`, naming neither side.
#[laravel::test(app = crate::app::testing)]
async fn a_changed_authorized_target_is_stale(app: Application) {
    fleet().await;
    let (project, instance) = served_instance("current", "current.test").await;
    let (other_project, other_instance) = served_instance("previous", "previous.test").await;
    let secrets = [project.to_string(), instance.to_string()];
    for surface in SURFACES {
        for expected in [
            json!({"project_id": other_project}),
            json!({"project_id": other_project, "instance_id": instance}),
            json!({"project_id": project, "instance_id": other_instance}),
            json!({"project_id": 999_999}),
        ] {
            leaks_nothing(
                &resolve(&app, "current.test", surface, Some(expected.clone()), None).await,
                "stale",
                &secrets,
            );
        }
    }
}

/// Access is the caller's own, read now: the Project and the Instance's node and worker node. A grant elsewhere, a
/// forged surface or a forged expected target never helps; a revoked grant ends `resolved` at the next read; and an
/// unauthorized caller never learns `stale` or any ID.
#[laravel::test(app = crate::app::testing)]
async fn access_follows_the_callers_grants_now(app: Application) {
    fleet().await;
    let (web_project, web) = served_instance("web", "web.test").await;
    let (split_project, split) = served_instance("split", "split.test").await;
    idb::set_worker_node(split, Some("work"), Utc::now())
        .await
        .unwrap();
    route_to(
        "split.example",
        "edge",
        None,
        "public",
        Some("https://split.test"),
    )
    .await;
    peer(&["other", "dev", "edge"]).await;
    let ip = Some(PEER_IP);

    for surface in SURFACES {
        assert_eq!(
            resolve(&app, "web.test", surface, None, ip).await,
            resolved(web_project, web, "direct")
        );
        // No grant to the split Instance's worker node: unauthorized, direct or through its proxy, whatever is forged.
        let secrets = [split_project.to_string(), split.to_string(), "work".into()];
        for host in ["split.test", "split.example"] {
            for expected in [
                None,
                Some(json!({"project_id": split_project, "instance_id": split})),
                Some(json!({"project_id": web_project, "instance_id": web})),
            ] {
                leaks_nothing(
                    &resolve(&app, host, surface, expected, ip).await,
                    "unauthorized",
                    &secrets,
                );
            }
        }
    }
    // A client cannot claim another surface or smuggle an identity into the body.
    for forged in [
        json!({"origin": "https://split.test", "surface": "gateway"}),
        json!({"origin": "https://split.test", "surface": "chrome", "node": "work"}),
        json!({"origin": "https://split.test", "surface": "chrome", "instance_id": split}),
        json!({"origin": "https://split.test", "surface": "chrome",
            "expected_target": {"project_id": split_project, "instance_id": split, "node": "work"}}),
    ] {
        let (code, reply) = post(&app, forged.clone(), ip).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{forged}: {reply}");
        assert!(!reply.to_string().contains("work"), "{reply}");
    }

    db::access::add_grant(PEER, "work", Utc::now())
        .await
        .unwrap();
    assert_eq!(
        resolve(&app, "split.example", "commander_browser", None, ip).await,
        resolved(split_project, split, "public_proxy")
    );

    // The grant to `dev` ends while the unrelated grants remain: both Instances are unauthorized again.
    assert!(db::access::remove_grant(PEER, "dev").await.unwrap());
    for host in ["web.test", "split.test", "split.example"] {
        leaks_nothing(
            &resolve(&app, host, "chrome", None, ip).await,
            "unauthorized",
            &[web.to_string(), split.to_string()],
        );
    }
    assert_eq!(operation_count().await, 0);
}

/// A sleeping Instance resolves and stays asleep: no Operation, no Instance or Route write.
#[laravel::test(app = crate::app::testing)]
async fn a_sleeping_instance_resolves_and_stays_asleep(app: Application) {
    fleet().await;
    let (project, instance) = served_instance("nap", "nap.test").await;
    route_to(
        "nap.example",
        "edge",
        None,
        "public",
        Some("https://nap.test"),
    )
    .await;
    idb::set_power(instance, power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let before_instance = idb::get(instance).await.unwrap().unwrap();
    let before_route = rdb::by_domain("nap.test").await.unwrap().unwrap();
    for surface in SURFACES {
        assert_eq!(
            resolve(&app, "nap.example", surface, None, None).await,
            resolved(project, instance, "public_proxy")
        );
    }
    assert_eq!(idb::get(instance).await.unwrap().unwrap(), before_instance);
    assert_eq!(
        rdb::by_domain("nap.test").await.unwrap().unwrap(),
        before_route
    );
    assert_eq!(operation_count().await, 0, "no Operation started");
}

/// Malformed origins and bodies are `422 validation.failed`, and no refusal repeats what was sent.
#[laravel::test(app = crate::app::testing)]
async fn malformed_requests_are_refused_without_echoing_them(app: Application) {
    fleet().await;
    served_instance("secret", "secret-host.test").await;
    for origin in [
        "secret-host.test",
        "http://secret-host.test",
        "https://secret-host.test/",
        "https://secret-host.test/page",
        "https://secret-host.test?q=secret",
        "https://secret-host.test#secret",
        "https://secret-host.test:443",
        "https://secret-host.test:8443",
        "https://user:secret@secret-host.test",
        "https://SECRET-HOST.test",
        "https://secret-host",
        "https://*.secret-host.test",
    ] {
        let (code, reply) = post(&app, json!({"origin": origin, "surface": "chrome"}), None).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{origin}: {reply}");
        assert_eq!(reply["error"]["code"], "validation.failed");
        assert!(reply["error"]["details"]["origin"].is_array(), "{reply}");
        assert!(!reply.to_string().contains("secret"), "{origin}: {reply}");
    }
    for body in [
        json!("https://secret-host.test"),
        json!(["https://secret-host.test"]),
        json!({"origin": "https://secret-host.test"}),
        json!({"origin": "https://secret-host.test", "surface": "secret"}),
        json!({"origin": "https://secret-host.test", "surface": "chrome", "selected_text": "secret"}),
        json!({"origin": "https://secret-host.test", "surface": "chrome", "screenshot": "secret"}),
        json!({"origin": "https://secret-host.test", "surface": "chrome", "expected_target": "secret"}),
    ] {
        let (code, reply) = post(&app, body.clone(), None).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {reply}");
        assert!(!reply.to_string().contains("secret"), "{body}: {reply}");
    }
    let response = app
        .post(URI)
        .header("content-type", "application/json")
        .body("{\"origin\": \"https://secret-host.test\", \"surface\": ")
        .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!response.text().contains("secret"));
}

fn project_only(project_id: i64, route: &str) -> Value {
    json!({"outcome": "resolved",
        "target": {"project_id": project_id, "instance_id": null, "route": route}})
}

/// A Project with no Instance, whose access is its own `node`.
async fn bare_project(slug: &str, node: &str) -> i64 {
    let fields = pdb::ProjectFields {
        name: slug.into(),
        slug: slug.into(),
        code: slug.to_uppercase()[..3].into(),
        kind: "laravel-app".into(),
        repository_url: None,
        repository_identity: None,
        source_access: "github_app".into(),
        default_branch: Some("main".into()),
        root: None,
        node: Some(node.into()),
        instructions: None,
        mail: orbit_proto::DevelopmentMail::default(),
        php_version: None,
        bun_version: None,
    };
    pdb::insert_project(&fields, Utc::now()).await.unwrap().id
}

async fn declare(project: i64, target: ProjectTarget, values: &[&str]) {
    let values: Vec<String> = values.iter().map(|value| (*value).to_owned()).collect();
    pdb::set_project_targets(project, target, &values)
        .await
        .unwrap();
}

/// Resolves a native app's bundle ID, expecting a 200, and answers `data`.
async fn resolve_app(
    app: &Application,
    bundle: &str,
    expected: Option<Value>,
    ip: Option<[u8; 4]>,
) -> Value {
    let mut body = json!({"surface": "native_app", "app_bundle_id": bundle});
    if let Some(expected) = expected {
        body["expected_target"] = expected;
    }
    let (code, reply) = post(app, body, ip).await;
    assert_eq!(code, StatusCode::OK, "{bundle}: {reply}");
    reply["data"].clone()
}

/// A host no Route serves resolves to the one Project that declares it exactly in `external_domains`, naming the
/// Project alone, even when the Project has no Instance. Never a parent, child or suffix of a declared domain.
#[laravel::test(app = crate::app::testing)]
async fn an_external_domain_resolves_to_its_project_alone(app: Application) {
    fleet().await;
    let (project, instance) = served_instance("shop", "shop.test").await;
    declare(
        project,
        ProjectTarget::ExternalDomain,
        &["shop.example.com", "www.shop.example.com"],
    )
    .await;
    let lone = bare_project("marketing", "other").await;
    declare(lone, ProjectTarget::ExternalDomain, &["acme.example"]).await;
    for surface in SURFACES {
        for host in ["shop.example.com", "www.shop.example.com"] {
            assert_eq!(
                resolve(&app, host, surface, None, None).await,
                project_only(project, "external_domain"),
                "{surface} {host}"
            );
        }
        assert_eq!(
            resolve(&app, "acme.example", surface, None, None).await,
            project_only(lone, "external_domain"),
            "a resolved answer naming only a Project"
        );
        assert_eq!(
            resolve(
                &app,
                "acme.example",
                surface,
                Some(json!({"project_id": lone})),
                None
            )
            .await,
            project_only(lone, "external_domain")
        );
        for miss in [
            "example.com",
            "api.shop.example.com",
            "shop.example.com.evil",
            "hop.example.com",
            "www.acme.example",
        ] {
            leaks_nothing(
                &resolve(&app, miss, surface, None, None).await,
                "unresolved",
                &[project.to_string(), lone.to_string(), instance.to_string()],
            );
        }
    }
    // A remembered Instance or another Project differs from the Project-only target.
    for expected in [
        json!({"project_id": project, "instance_id": instance}),
        json!({"project_id": lone}),
    ] {
        leaks_nothing(
            &resolve(&app, "shop.example.com", "chrome", Some(expected), None).await,
            "stale",
            &[project.to_string(), instance.to_string()],
        );
    }
    // `[]` clears the declaration: the host no longer resolves.
    declare(lone, ProjectTarget::ExternalDomain, &[]).await;
    assert_eq!(
        resolve(&app, "acme.example", "chrome", None, None).await,
        bare("unresolved")
    );
    assert_eq!(operation_count().await, 0);
}

/// A managed Route or public proxy stays authoritative over a Project's declared external domain, including when the
/// Route answer is `ambiguous`: the declaration never breaks a tie or replaces a Route match.
#[laravel::test(app = crate::app::testing)]
async fn routes_take_precedence_over_external_domains(app: Application) {
    fleet().await;
    let (routed, instance) = served_instance("routed", "routed.test").await;
    route_to(
        "routed.example",
        "edge",
        None,
        "public",
        Some("https://routed.test"),
    )
    .await;
    let claimant = bare_project("claimant", "other").await;
    declare(
        claimant,
        ProjectTarget::ExternalDomain,
        &["routed.test", "routed.example", "moving.example"],
    )
    .await;
    assert_eq!(
        resolve(&app, "routed.test", "chrome", None, None).await,
        resolved(routed, instance, "direct")
    );
    assert_eq!(
        resolve(&app, "routed.example", "commander_browser", None, None).await,
        resolved(routed, instance, "public_proxy")
    );
    // A Route change touching a proxy: `ambiguous`, never the declaring Project.
    let (_, moving) = served_instance("moving", "moving.test").await;
    let proxy = route_to(
        "moving.example",
        "edge",
        None,
        "public",
        Some("https://moving.test"),
    )
    .await;
    db::insert_operation(&db::Operation {
        id: uuid::Uuid::new_v4(),
        node: "edge".into(),
        kind: "route.update".into(),
        input: json!({"route_id": proxy, "domain": "moving.example"}),
        status: db::Status::Running,
        result: None,
        error: None,
        error_code: None,
        created_at: Utc::now(),
        finished_at: None,
    })
    .await
    .unwrap();
    leaks_nothing(
        &resolve(&app, "moving.example", "chrome", None, None).await,
        "ambiguous",
        &[claimant.to_string(), moving.to_string()],
    );
}

/// Two Projects declaring one external domain or bundle ID are `ambiguous` for every caller, naming neither: the
/// Gateway never picks the first.
#[laravel::test(app = crate::app::testing)]
async fn a_value_two_projects_declare_is_ambiguous(app: Application) {
    fleet().await;
    let first = bare_project("first", "dev").await;
    let second = bare_project("second", "other").await;
    for project in [first, second] {
        declare(project, ProjectTarget::ExternalDomain, &["shared.example"]).await;
        declare(project, ProjectTarget::AppBundleId, &["com.shared.app"]).await;
    }
    peer(&["dev"]).await;
    let secrets = [first.to_string(), second.to_string()];
    for ip in [None, Some(PEER_IP)] {
        for surface in SURFACES {
            leaks_nothing(
                &resolve(&app, "shared.example", surface, None, ip).await,
                "ambiguous",
                &secrets,
            );
        }
        for expected in [None, Some(json!({"project_id": first}))] {
            leaks_nothing(
                &resolve_app(&app, "com.shared.app", expected, ip).await,
                "ambiguous",
                &secrets,
            );
        }
    }
    // Once one Project withdraws, the other resolves.
    declare(second, ProjectTarget::AppBundleId, &[]).await;
    assert_eq!(
        resolve_app(&app, "com.shared.app", None, None).await,
        project_only(first, "app_bundle_id")
    );
}

/// A native app's bundle ID resolves to the one Project declaring it, case-insensitively and exactly: never a prefix,
/// suffix or sibling bundle ID.
#[laravel::test(app = crate::app::testing)]
async fn a_native_app_bundle_id_resolves_to_its_project(app: Application) {
    fleet().await;
    let (project, instance) = served_instance("desk", "desk.test").await;
    declare(project, ProjectTarget::AppBundleId, &["com.acme.desk"]).await;
    for bundle in ["com.acme.desk", "com.Acme.Desk", "COM.ACME.DESK"] {
        assert_eq!(
            resolve_app(&app, bundle, None, None).await,
            project_only(project, "app_bundle_id"),
            "{bundle}"
        );
    }
    for miss in [
        "com.acme",
        "com.acme.desk.helper",
        "acme.desk",
        "com.acme.desk2",
    ] {
        leaks_nothing(
            &resolve_app(&app, miss, None, None).await,
            "unresolved",
            &[project.to_string(), instance.to_string()],
        );
    }
    leaks_nothing(
        &resolve_app(
            &app,
            "com.acme.desk",
            Some(json!({"project_id": project, "instance_id": instance})),
            None,
        )
        .await,
        "stale",
        &[project.to_string()],
    );
    // A bundle ID never matches the origin lookup, nor a host the bundle lookup.
    declare(project, ProjectTarget::ExternalDomain, &["desk.example"]).await;
    assert_eq!(
        resolve_app(&app, "desk.example", None, None).await,
        bare("unresolved")
    );
    assert_eq!(
        resolve(&app, "com.acme.desk", "chrome", None, None).await,
        bare("unresolved")
    );
    assert_eq!(operation_count().await, 0);
}

/// A Project-only target needs the caller's access to the Project now. A declared value or a forged expected target
/// never grants it, an unauthorized caller learns nothing, and a revoked grant ends `resolved` at the next read.
#[laravel::test(app = crate::app::testing)]
async fn project_only_targets_follow_the_callers_grants_now(app: Application) {
    fleet().await;
    let hidden = bare_project("hidden", "work").await;
    declare(hidden, ProjectTarget::ExternalDomain, &["hidden.example"]).await;
    declare(hidden, ProjectTarget::AppBundleId, &["com.hidden.app"]).await;
    let (open, _) = served_instance("open", "open.test").await;
    declare(open, ProjectTarget::ExternalDomain, &["open.example"]).await;
    declare(open, ProjectTarget::AppBundleId, &["com.open.app"]).await;
    peer(&["dev", "edge"]).await;
    let ip = Some(PEER_IP);

    assert_eq!(
        resolve(&app, "open.example", "chrome", None, ip).await,
        project_only(open, "external_domain")
    );
    assert_eq!(
        resolve_app(&app, "com.open.app", None, ip).await,
        project_only(open, "app_bundle_id")
    );
    let secrets = [hidden.to_string(), "work".into(), "hidden".into()];
    for expected in [
        None,
        Some(json!({"project_id": hidden})),
        Some(json!({"project_id": open})),
    ] {
        for surface in SURFACES {
            leaks_nothing(
                &resolve(&app, "hidden.example", surface, expected.clone(), ip).await,
                "unauthorized",
                &secrets,
            );
        }
        leaks_nothing(
            &resolve_app(&app, "com.hidden.app", expected, ip).await,
            "unauthorized",
            &secrets,
        );
    }
    db::access::add_grant(PEER, "work", Utc::now())
        .await
        .unwrap();
    assert_eq!(
        resolve_app(&app, "com.hidden.app", None, ip).await,
        project_only(hidden, "app_bundle_id")
    );
    assert!(db::access::remove_grant(PEER, "work").await.unwrap());
    assert!(db::access::remove_grant(PEER, "dev").await.unwrap());
    for (data, id) in [
        (
            resolve(&app, "hidden.example", "chrome", None, ip).await,
            hidden,
        ),
        (resolve_app(&app, "com.open.app", None, ip).await, open),
    ] {
        leaks_nothing(&data, "unauthorized", &[id.to_string()]);
    }
}

/// A Project-only target whose only Instance sleeps resolves without touching it: no Operation, no Instance write.
#[laravel::test(app = crate::app::testing)]
async fn a_project_only_target_never_wakes_its_sleeping_instance(app: Application) {
    fleet().await;
    let (project, instance) = served_instance("doze", "doze.test").await;
    declare(project, ProjectTarget::ExternalDomain, &["doze.example"]).await;
    declare(project, ProjectTarget::AppBundleId, &["com.doze.app"]).await;
    idb::set_power(instance, power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let before = idb::get(instance).await.unwrap().unwrap();
    for surface in SURFACES {
        assert_eq!(
            resolve(&app, "doze.example", surface, None, None).await,
            project_only(project, "external_domain")
        );
    }
    assert_eq!(
        resolve_app(&app, "com.doze.app", None, None).await,
        project_only(project, "app_bundle_id")
    );
    assert_eq!(idb::get(instance).await.unwrap().unwrap(), before);
    assert_eq!(operation_count().await, 0, "no Operation started");
}

/// Without the conn extension no panel is registered: a panel capture is `unresolved`, whatever it claims.
#[laravel::test(app = crate::app::testing)]
async fn an_unregistered_panel_is_unresolved(app: Application) {
    fleet().await;
    let (project, _) = served_instance("tasks", "tasks.test").await;
    let (code, reply) = post(
        &app,
        json!({"surface": "conn_panel", "panel_id": "tasks",
            "expected_target": {"project_id": project}}),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    leaks_nothing(&reply["data"], "unresolved", &[project.to_string()]);
}
