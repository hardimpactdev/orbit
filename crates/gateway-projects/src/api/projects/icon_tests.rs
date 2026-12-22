//! The Project's shared metadata through the public Project routes: its icon and `icon_revision`, and the
//! `external_domains` and `app_bundle_ids` annotation target resolution matches captures against.

use laravel::Application;

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};

const P: &str = "/api/v1/projects";

fn laravel(slug: &str) -> Value {
    json!({
        "slug": slug,
        "type": "laravel-app",
        "repository_url": format!("https://github.com/acme/{slug}.git"),
        "root": "public",
    })
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

async fn create(s: &TestState, body: Value) -> (StatusCode, Value) {
    call(s, Method::POST, P, Some(body)).await
}

async fn patch(s: &TestState, slug: &str, body: Value) -> (StatusCode, Value) {
    call(s, Method::PATCH, &format!("{P}/{slug}"), Some(body)).await
}

async fn show(s: &TestState, slug: &str) -> Value {
    let (status, body) = call(s, Method::GET, &format!("{P}/{slug}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
}

async fn listed(s: &TestState, slug: &str) -> Value {
    let (status, body) = call(s, Method::GET, P, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["slug"] == slug)
        .cloned()
        .unwrap()
}

/// Asserts show and list both answer `icon` and `icon_revision`.
async fn assert_icon(s: &TestState, slug: &str, icon: &Value, revision: i64) {
    for p in [show(s, slug).await, listed(s, slug).await] {
        assert_eq!(&p["icon"], icon, "{p}");
        assert_eq!(p["icon_revision"], revision, "{p}");
    }
}

async fn refused(s: &TestState, slug: &str, body: Value, status: StatusCode, error: &str) -> Value {
    let (got, reply) = patch(s, slug, body).await;
    assert_eq!((got, code(&reply)), (status, error), "{reply}");
    reply
}

#[laravel::test(app = crate::app::testing)]
async fn icon_lifecycle_for_every_kind(app: Application) {
    let s = state(&app).await;
    let lucide = json!({"kind": "lucide", "name": "rocket", "color": "gray"});
    let emoji = json!({"kind": "emoji", "emoji": "🚀"});
    let monogram = json!({"kind": "monogram", "text": "OR", "color": "rose"});

    // Without an icon the Project answers null with revision 0.
    let (status, created) = create(&s, laravel("orbit")).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["data"]["icon"], Value::Null);
    assert_eq!(created["data"]["icon_revision"], 0);
    assert_icon(&s, "orbit", &Value::Null, 0).await;

    let mut revision = 0;
    for icon in [&lucide, &emoji, &monogram] {
        let (status, updated) = patch(
            &s,
            "orbit",
            json!({"icon": icon, "expected_icon_revision": revision}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        revision += 1;
        assert_eq!(updated["data"]["icon"], *icon);
        assert_eq!(updated["data"]["icon_revision"], revision);
        assert_icon(&s, "orbit", icon, revision).await;
    }

    // Clearing moves the revision on; it never resets.
    let (status, cleared) = patch(
        &s,
        "orbit",
        json!({"icon": null, "expected_icon_revision": revision}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert_eq!(cleared["data"]["icon"], Value::Null);
    assert_eq!(cleared["data"]["icon_revision"], revision + 1);
    assert_icon(&s, "orbit", &Value::Null, revision + 1).await;
}

#[laravel::test(app = crate::app::testing)]
async fn icon_on_create_is_its_first_revision_and_part_of_its_identity(app: Application) {
    let s = state(&app).await;
    let icon = json!({"kind": "emoji", "emoji": "🛰️"});
    let mut body = laravel("orbit");
    body["icon"] = icon.clone();
    let (status, created) = create(&s, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["data"]["icon"], icon);
    assert_eq!(created["data"]["icon_revision"], 1);
    assert_icon(&s, "orbit", &icon, 1).await;

    // A retry with the same icon or none matches; another icon is another identity.
    assert_eq!(create(&s, body.clone()).await.0, StatusCode::OK);
    assert_eq!(create(&s, laravel("orbit")).await.0, StatusCode::OK);
    body["icon"] = json!({"kind": "emoji", "emoji": "🚀"});
    let (status, reply) = create(&s, body).await;
    assert_eq!(
        (status, code(&reply)),
        (StatusCode::CONFLICT, "project.identity_conflict")
    );
    assert_icon(&s, "orbit", &icon, 1).await;

    // `null` on create means none.
    let mut generic = json!({"slug": "box", "type": "generic", "icon": null});
    let (status, created) = create(&s, generic.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(
        (
            created["data"]["icon"].clone(),
            created["data"]["icon_revision"].clone()
        ),
        (Value::Null, json!(0))
    );
    generic["icon"] = json!({"kind": "lucide", "name": "box", "color": "sky"});
    let (status, reply) = create(&s, generic).await;
    assert_eq!(
        (status, code(&reply)),
        (StatusCode::CONFLICT, "project.identity_conflict")
    );
}

#[laravel::test(app = crate::app::testing)]
async fn icon_rejects_favicon_paths_and_invalid_icons(app: Application) {
    let s = state(&app).await;
    assert_eq!(create(&s, laravel("orbit")).await.0, StatusCode::CREATED);
    for bad in [
        json!({"kind": "favicon", "faviconPath": "public/favicon.ico"}),
        json!({"kind": "lucide", "name": "rocket", "color": "gray", "faviconPath": "favicon.ico"}),
        json!({"faviconPath": "favicon.ico"}),
        json!({"kind": "lucide", "name": "rocket", "color": "magenta"}),
        json!({"kind": "lucide", "name": "rocket", "color": "Gray"}),
        json!({"kind": "lucide", "name": "rocket"}),
        json!({"kind": "lucide", "name": "Rocket Ship", "color": "gray"}),
        json!({"kind": "lucide", "name": "", "color": "gray"}),
        json!({"kind": "monogram", "text": "ORB", "color": "rose"}),
        json!({"kind": "monogram", "text": "", "color": "rose"}),
        json!({"kind": "monogram", "text": "OR", "color": "black"}),
        json!({"kind": "emoji", "emoji": ""}),
        json!({"kind": "emoji", "emoji": "🚀🚀"}),
        json!({"kind": "emoji", "emoji": "🚀", "color": "gray"}),
        json!({"kind": "image", "url": "https://example.test/icon.png"}),
        json!("rocket"),
        json!(7),
    ] {
        let reply = refused(
            &s,
            "orbit",
            json!({"icon": bad, "expected_icon_revision": 0}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        )
        .await;
        assert!(
            reply["error"]["details"]["icon"].is_array(),
            "{bad}: {reply}"
        );
        let mut body = laravel("other");
        body["icon"] = bad.clone();
        let (status, reply) = create(&s, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {reply}");
    }
    let reply = refused(
        &s,
        "orbit",
        json!({"icon": {"faviconPath": "favicon.ico"}, "expected_icon_revision": 0}),
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    )
    .await;
    assert!(
        reply.to_string().contains("faviconPath is local"),
        "{reply}"
    );
    // Two-character monograms count characters, not bytes, and every color is accepted.
    let (status, reply) = patch(
        &s,
        "orbit",
        json!({"icon": {"kind": "monogram", "text": "ÉÅ", "color": "fuchsia"}, "expected_icon_revision": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_icon(&s, "orbit", &reply["data"]["icon"], 1).await;
    let colors = [
        "gray", "red", "orange", "amber", "yellow", "lime", "green", "emerald", "teal", "cyan",
        "sky", "blue", "indigo", "violet", "purple", "fuchsia", "pink", "rose",
    ];
    for (revision, color) in (1..).zip(colors) {
        let (status, reply) = patch(
            &s,
            "orbit",
            json!({"icon": {"kind": "lucide", "name": "git-branch", "color": color}, "expected_icon_revision": revision}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{color}: {reply}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn icon_writes_require_the_expected_revision(app: Application) {
    let s = state(&app).await;
    assert_eq!(create(&s, laravel("orbit")).await.0, StatusCode::CREATED);
    let icon = json!({"kind": "emoji", "emoji": "🚀"});
    for body in [
        json!({"icon": icon}),
        json!({"icon": null}),
        json!({"icon": icon, "name": "Orbit"}),
        json!({"icon": icon, "expected_icon_revision": -1}),
        json!({"icon": icon, "expected_icon_revision": "0"}),
        json!({"icon": icon, "expected_icon_revision": null}),
        json!({"icon": icon, "expected_icon_revision": 0.5}),
        json!({"expected_icon_revision": 0}),
    ] {
        let reply = refused(
            &s,
            "orbit",
            body.clone(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        )
        .await;
        assert!(
            reply["error"]["details"]["expected_icon_revision"].is_array(),
            "{body}: {reply}"
        );
    }
    // Nothing was written, the name included.
    let shown = show(&s, "orbit").await;
    assert_eq!(shown["name"], "orbit");
    assert_icon(&s, "orbit", &Value::Null, 0).await;
}

#[laravel::test(app = crate::app::testing)]
async fn stale_icon_writes_answer_icon_revision_conflict(app: Application) {
    let s = state(&app).await;
    assert_eq!(create(&s, laravel("orbit")).await.0, StatusCode::CREATED);
    let rocket = json!({"kind": "emoji", "emoji": "🚀"});
    let monogram = json!({"kind": "monogram", "text": "OR", "color": "blue"});

    // Client A and client B both read revision 0; A writes first.
    let (status, _) = patch(
        &s,
        "orbit",
        json!({"icon": rocket, "expected_icon_revision": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reply = refused(
        &s,
        "orbit",
        json!({"icon": monogram, "expected_icon_revision": 0}),
        StatusCode::CONFLICT,
        "project.icon_revision_conflict",
    )
    .await;
    assert_eq!(reply["error"]["details"]["icon_revision"], 1, "{reply}");
    assert_icon(&s, "orbit", &rocket, 1).await;

    // A stale duplicate of the stored icon is still refused, so the stale client learns it is stale.
    let reply = refused(
        &s,
        "orbit",
        json!({"icon": rocket, "expected_icon_revision": 0}),
        StatusCode::CONFLICT,
        "project.icon_revision_conflict",
    )
    .await;
    assert_eq!(reply["error"]["details"]["icon_revision"], 1);
    // A future revision is as stale as a past one.
    refused(
        &s,
        "orbit",
        json!({"icon": rocket, "expected_icon_revision": 9}),
        StatusCode::CONFLICT,
        "project.icon_revision_conflict",
    )
    .await;
    // A current duplicate changes nothing.
    let (status, same) = patch(
        &s,
        "orbit",
        json!({"icon": rocket, "expected_icon_revision": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["data"]["icon_revision"], 1);

    // A clears the icon; B, still on revision 1, cannot revive it.
    let (status, _) = patch(
        &s,
        "orbit",
        json!({"icon": null, "expected_icon_revision": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reply = refused(
        &s,
        "orbit",
        json!({"icon": rocket, "expected_icon_revision": 1}),
        StatusCode::CONFLICT,
        "project.icon_revision_conflict",
    )
    .await;
    assert_eq!(reply["error"]["details"]["icon_revision"], 2);
    // A stale clear of an already cleared icon is refused too.
    refused(
        &s,
        "orbit",
        json!({"icon": null, "expected_icon_revision": 1}),
        StatusCode::CONFLICT,
        "project.icon_revision_conflict",
    )
    .await;
    assert_icon(&s, "orbit", &Value::Null, 2).await;

    // A refused icon write takes the update's other fields down with it.
    refused(
        &s,
        "orbit",
        json!({"icon": monogram, "expected_icon_revision": 0, "name": "Renamed"}),
        StatusCode::CONFLICT,
        "project.icon_revision_conflict",
    )
    .await;
    assert_eq!(show(&s, "orbit").await["name"], "orbit");
    // An accepted one applies with them.
    let (status, both) = patch(
        &s,
        "orbit",
        json!({"icon": monogram, "expected_icon_revision": 2, "name": "Renamed"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{both}");
    assert_eq!(both["data"]["name"], "Renamed");
    assert_icon(&s, "orbit", &monogram, 3).await;
}

#[laravel::test(app = crate::app::testing)]
async fn legacy_updates_without_icon_keep_icon_and_revision(app: Application) {
    let s = state(&app).await;
    let mut body = laravel("orbit");
    body["icon"] = json!({"kind": "lucide", "name": "rocket", "color": "teal"});
    assert_eq!(create(&s, body).await.0, StatusCode::CREATED);
    for legacy in [
        json!({"name": "Orbit"}),
        json!({"instructions": "Run the tests."}),
        json!({"code": "ORX"}),
        json!({"default_branch": "main"}),
        json!({"nested_fleet": null}),
    ] {
        let (status, updated) = patch(&s, "orbit", legacy.clone()).await;
        assert_eq!(status, StatusCode::OK, "{legacy}: {updated}");
        assert_eq!(updated["data"]["icon"]["name"], "rocket");
        assert_eq!(updated["data"]["icon_revision"], 1);
    }
    assert_icon(
        &s,
        "orbit",
        &json!({"kind": "lucide", "name": "rocket", "color": "teal"}),
        1,
    )
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn icon_changes_separately_from_a_generic_conversion(app: Application) {
    let s = state(&app).await;
    let (status, _) = create(&s, json!({"slug": "vault", "type": "generic"})).await;
    assert_eq!(status, StatusCode::CREATED);
    let reply = refused(
        &s,
        "vault",
        json!({
            "type": "monorepo",
            "repository_url": "https://github.com/acme/vault.git",
            "source_access": "github_app",
            "default_branch": "main",
            "root": "Mac",
            "icon": {"kind": "emoji", "emoji": "🔐"},
            "expected_icon_revision": 0,
        }),
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    )
    .await;
    assert!(reply["error"]["details"]["icon"].is_array(), "{reply}");
    assert_eq!(show(&s, "vault").await["type"], "generic");
    // A generic Project takes an icon on its own.
    let (status, updated) = patch(
        &s,
        "vault",
        json!({"icon": {"kind": "emoji", "emoji": "🔐"}, "expected_icon_revision": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["icon_revision"], 1);
}

/// Asserts show and list both answer the Project's target lists.
async fn assert_targets(s: &TestState, slug: &str, domains: Value, bundle_ids: Value) {
    for p in [show(s, slug).await, listed(s, slug).await] {
        assert_eq!(p["external_domains"], domains, "{p}");
        assert_eq!(p["app_bundle_ids"], bundle_ids, "{p}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn target_lists_default_empty_are_canonical_and_patch_keeps_or_clears_them(app: Application) {
    let s = state(&app).await;
    let (status, created) = create(&s, laravel("plain")).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["data"]["external_domains"], json!([]));
    assert_eq!(created["data"]["app_bundle_ids"], json!([]));

    // Create stores the canonical forms, sorted, each once.
    let mut body = laravel("shop");
    body["external_domains"] = json!(["Shop.Example.com", "admin.example.com", "shop.example.com"]);
    body["app_bundle_ids"] = json!(["com.Acme.Shop"]);
    let (status, created) = create(&s, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_targets(
        &s,
        "shop",
        json!(["admin.example.com", "shop.example.com"]),
        json!(["com.acme.shop"]),
    )
    .await;
    // A retry with the same values in another spelling is the same Project; other values are not.
    body["external_domains"] = json!(["shop.example.com", "ADMIN.example.com"]);
    assert_eq!(create(&s, body.clone()).await.0, StatusCode::OK);
    body["app_bundle_ids"] = json!([]);
    let (status, reply) = create(&s, body).await;
    assert_eq!(
        (status, code(&reply)),
        (StatusCode::CONFLICT, "project.identity_conflict")
    );

    // Omitting a list keeps it; sending one replaces it; `[]` clears it.
    let (status, updated) = patch(&s, "shop", json!({"name": "Shop"})).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_targets(
        &s,
        "shop",
        json!(["admin.example.com", "shop.example.com"]),
        json!(["com.acme.shop"]),
    )
    .await;
    let (status, updated) = patch(
        &s,
        "shop",
        json!({"external_domains": ["shop.example.net"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(
        updated["data"]["external_domains"],
        json!(["shop.example.net"])
    );
    assert_eq!(updated["data"]["app_bundle_ids"], json!(["com.acme.shop"]));
    let (status, _) = patch(&s, "shop", json!({"app_bundle_ids": []})).await;
    assert_eq!(status, StatusCode::OK);
    assert_targets(&s, "shop", json!(["shop.example.net"]), json!([])).await;

    // Another Project may declare the same values, so resolution can see the ambiguity.
    let (status, updated) = patch(
        &s,
        "plain",
        json!({"external_domains": ["shop.example.net"], "app_bundle_ids": ["com.acme.shop"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_targets(
        &s,
        "plain",
        json!(["shop.example.net"]),
        json!(["com.acme.shop"]),
    )
    .await;

    // Destroying the Project drops its values.
    let (status, _) = call(&s, Method::DELETE, &format!("{P}/plain"), None).await;
    assert_eq!(status, StatusCode::OK);
    let mut again = laravel("plain");
    again["repository_url"] = json!("https://github.com/acme/plain-again.git");
    let (status, recreated) = create(&s, again).await;
    assert_eq!(status, StatusCode::CREATED, "{recreated}");
    assert_eq!(recreated["data"]["external_domains"], json!([]));
}

#[laravel::test(app = crate::app::testing)]
async fn target_lists_refuse_patterns_locators_and_malformed_values(app: Application) {
    let s = state(&app).await;
    let (status, _) = create(&s, laravel("shop")).await;
    assert_eq!(status, StatusCode::CREATED);
    for domain in [
        "*.example.com",
        ".example.com",
        "https://example.com",
        "user:secret@example.com",
        "example.com:8443",
        "example.com/path",
        "example.com?q=1",
        "localhost",
        "10.0.0.1",
        "exa mple.com",
    ] {
        let reply = refused(
            &s,
            "shop",
            json!({"external_domains": ["ok.example.com", domain]}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        )
        .await;
        assert!(
            reply["error"]["details"]["external_domains.1"].is_array(),
            "{domain}: {reply}"
        );
        // The secret in a refused value never comes back.
        assert!(!reply.to_string().contains("secret"), "{reply}");
    }
    for bundle_id in [
        "com.acme.*",
        "acme",
        "com..acme",
        "com.acme/app",
        "com.acme_app.x",
    ] {
        let reply = refused(
            &s,
            "shop",
            json!({"app_bundle_ids": [bundle_id]}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        )
        .await;
        assert!(
            reply["error"]["details"]["app_bundle_ids.0"].is_array(),
            "{bundle_id}: {reply}"
        );
    }
    for body in [
        json!({"external_domains": null}),
        json!({"external_domains": "example.com"}),
        json!({"app_bundle_ids": [7]}),
    ] {
        refused(
            &s,
            "shop",
            body,
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
        )
        .await;
    }
    let mut create_body = laravel("bad");
    create_body["external_domains"] = json!(["*.example.com"]);
    let (status, reply) = create(&s, create_body).await;
    assert_eq!(
        (status, code(&reply)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed"),
        "{reply}"
    );
    // Nothing refused was stored.
    assert_targets(&s, "shop", json!([]), json!([])).await;
}

#[laravel::test(app = crate::app::testing)]
async fn egress_allow_project_update_sets_and_clears(app: Application) {
    let s = state(&app).await;
    let (status, body) = create(&s, json!({"slug":"shop","type":"generic"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["egress_allow_domains"], json!([]));
    for domains in [
        json!(["api.github.com", "*.githubusercontent.com"]),
        json!([]),
    ] {
        let (status, body) = patch(&s, "shop", json!({"egress_allow_domains":domains})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["egress_allow_domains"], domains);
        assert_eq!(show(&s, "shop").await["egress_allow_domains"], domains);
        assert_eq!(listed(&s, "shop").await["egress_allow_domains"], domains);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn egress_allow_project_rejects_ip_port_scheme_and_path(app: Application) {
    let s = state(&app).await;
    crate::api::tests::project("shop").await;
    for domain in [
        "127.0.0.1",
        "::1",
        "*.10.0.0.1",
        "127.0.0.0x1",
        "*.127.0.0.0x1",
        "0177.0x1",
        "*.0x7f.0x1",
        "example.com:443",
        "https://example.com",
        "example.com/path",
        "Example.com",
        "a.*.com",
        "*.*.example.com",
        "-a.example.com",
    ] {
        let (status, body) = patch(
            &s,
            "shop",
            json!({"egress_allow_domains":["ok.example.com",domain]}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{domain}: {body}");
        assert_eq!(code(&body), "validation.failed");
    }
    let host = [
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(61),
    ]
    .join(".");
    for invalid in [
        Value::Null,
        json!("example.com"),
        json!([false]),
        json!([format!("*.{host}")]),
        json!(vec!["a.com"; 257]),
    ] {
        let (status, body) = patch(&s, "shop", json!({"egress_allow_domains":invalid})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    assert_eq!(show(&s, "shop").await["egress_allow_domains"], json!([]));
    let (status, body) = patch(&s, "shop", json!({"egress_allow_domains":vec![host;256]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[laravel::test(app = crate::app::testing)]
async fn egress_allow_project_dedupes_and_keeps_order(app: Application) {
    let s = state(&app).await;
    crate::api::tests::project("shop").await;
    let (status, body) = patch(
        &s,
        "shop",
        json!({"egress_allow_domains":["z.com","*.a.com","z.com","a.com","*.a.com"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        show(&s, "shop").await["egress_allow_domains"],
        json!(["z.com", "*.a.com", "a.com"])
    );
}

#[laravel::test(app = crate::app::testing)]
async fn egress_allow_external_domains_unchanged(app: Application) {
    let s = state(&app).await;
    crate::api::tests::project("shop").await;
    let (_, body) = patch(
        &s,
        "shop",
        json!({"external_domains":["Z.com","a.com"],"egress_allow_domains":["*.z.com"]}),
    )
    .await;
    assert_eq!(body["data"]["external_domains"], json!(["a.com", "z.com"]));
    let (status, _) = patch(
        &s,
        "shop",
        json!({"external_domains":["*.z.com"],"egress_allow_domains":[]}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, body) = patch(&s, "shop", json!({"external_domains":[]})).await;
    assert_eq!(body["data"]["egress_allow_domains"], json!(["*.z.com"]));
}
