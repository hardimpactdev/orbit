//! The Project's shared icon and its `icon_revision` through the public Project routes.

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
