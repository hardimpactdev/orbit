//! `task:preview` and `task:preview:image` through the real router: a synthetic capture goes from the node's bucket
//! through the verified transfer to the people and the reviewer who may open it. `sabre` runs Instance `shop`, which
//! belongs to the task, and Instance `cafe`, which does not.

use std::net::IpAddr;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_ai_forwarder::NODE_PROOF;
use orbit_hub_core::objects::previews::{PIXELS, chunk, image as png_of, pixel};
use orbit_proto::preview::{CapturedImage, MAX_IMAGE_BYTES};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::annotations_tests::{fleet, project_id};
use crate::AppState;
use crate::access::instance_caller::HEADER;
use crate::api::tests::{HubRequests as _, SERVING_IP};
use crate::db;

const SABRE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 44, 0, 10));
const OLD: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "2222222222222222222222222222222222222222";
const SECRET: &str = "synthetic-secret";

fn hex(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(bytes))
}

async fn run(statement: &'static str, args: &[&str]) {
    let mut query = db::sql(statement).unwrap();
    for arg in args {
        query = query.bind((*arg).to_owned());
    }
    query.statement().await.unwrap();
}

/// Puts `bytes` into `sabre`'s bucket and has the Hub take them as the node reported them in `claim`.
async fn take(
    app: &Application,
    instance: i64,
    bytes: Vec<u8>,
    claim: impl FnOnce(&mut CapturedImage),
) -> Result<Vec<u8>, &'static str> {
    let state = app.resolve::<AppState>().await;
    let agent = state.bus.agent().unwrap();
    let bucket = orbit_proto::object::out_bucket(&state.subject_prefix, "sabre");
    let mut image = CapturedImage {
        object: Uuid::new_v4(),
        bytes: bytes.len() as u64,
        sha256: hex(&bytes),
    };
    agent.put_object(&bucket, &image.object.to_string(), bytes);
    claim(&mut image);
    let host = laravel::resolve::<dyn orbit_extension::Host>()
        .await
        .unwrap();
    let taken = host.take_preview_image(instance, &image).await;
    taken.map(|png| png.bytes).map_err(|refusal| {
        assert!(
            !refusal.message.contains(&image.object.to_string()),
            "{}",
            refusal.message
        );
        refusal.code
    })
}

/// Records a result of the task with one screenshot, as its check does.
async fn recorded(id: &str, commit: &str, png: &[u8]) {
    run(
        "INSERT INTO task_previews (id, task_id, commit_sha, base_sha, state, detail, affected, paths, created_at)
         VALUES (?1, 1, ?2, ?3, 'verified', '1 view captured on this commit.', 1, '[\"web/<b>.css\"]', '2026-12-27 10:00:00+00:00')",
        &[id, commit, OLD],
    )
    .await;
    db::sql(
        "INSERT INTO task_preview_views (preview_id, position, view, action, sha256, width, height, png)
         VALUES (?1, 1, '/cart', 'Add an item', ?2, 1, 1, ?3)",
    )
    .unwrap()
    .bind(id)
    .bind(hex(png))
    .bind(png.to_vec())
    .statement()
    .await
    .unwrap();
    run(
        "INSERT INTO task_published_revisions (task_id, commit_sha, pr_number, pr_url, published_at)
         VALUES (1, ?1, 7, 'https://github.com/acme/shop/pull/7', '2026-12-27 10:00:00+00:00')",
        &[commit],
    )
    .await;
}

/// The test Hub with a node agent, whose buckets the fake keeps.
fn app() -> Application {
    crate::app::testing_with(|state| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        let bus = crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix);
        state.bus = std::sync::Arc::new(bus.with_agent(agent));
    })
}

#[laravel::test(app = app)]
async fn preview_artifact_access(app: Application) {
    fleet().await;
    let key = nkeys::KeyPair::new_user();
    db::set_role("sabre", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    db::set_nats_key("sabre", &key.public_key()).await.unwrap();
    let cafe = crate::api::tests::instance_on("sabre", "cafe", "laravel-app", "active").await;
    let shop: i64 = db::sql("SELECT id FROM instances WHERE project_id = ?1")
        .unwrap()
        .bind(project_id("shop").await)
        .scalar()
        .await
        .unwrap()
        .unwrap();
    for slug in ["ai-router", "tasks"] {
        run(
            "INSERT OR IGNORE INTO extension_switches (slug, enabled_at) VALUES (?1, '2026-12-27')",
            &[slug],
        )
        .await;
    }
    db::sql(
        "INSERT INTO tasks (id, project_id, title, brief, status, created_at, updated_at)
         VALUES (1, ?1, 'Work', 'b', 'reviewing', '2026-12-27 10:00:00+00:00', '2026-12-27 10:00:00+00:00')",
    )
    .unwrap()
    .bind(project_id("shop").await)
    .statement()
    .await
    .unwrap();
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (1, 'task-1', ?1)")
        .unwrap()
        .bind(shop)
        .statement()
        .await
        .unwrap();

    // Only the whole PNG the node reported is taken, once, and without what a browser wrote beside its pixels.
    let secret = chunk(
        b"tEXt",
        format!("Source\0https://app/?token={SECRET}").as_bytes(),
    );
    let png = take(&app, shop, pixel(&secret), |_| ()).await.unwrap();
    assert_eq!(png, pixel(&[]));
    for (bytes, code) in [
        (b"not an image".to_vec(), "tasks.preview_refused"),
        (pixel(&[])[..40].to_vec(), "tasks.preview_refused"),
        // Right size, digest and chunk checksums, and no pixels anybody could see.
        (
            png_of([0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0], &[], &PIXELS[..1]),
            "tasks.preview_refused",
        ),
        (
            vec![0; usize::try_from(MAX_IMAGE_BYTES).unwrap() + 1],
            "tasks.preview_refused",
        ),
    ] {
        assert_eq!(take(&app, shop, bytes, |_| ()).await, Err(code));
    }
    let altered = take(&app, shop, pixel(&[]), |image| image.sha256 = hex(b"other")).await;
    assert_eq!(altered, Err("tasks.preview_refused"));
    let missing = take(&app, shop, pixel(&[]), |image| {
        image.object = Uuid::new_v4()
    })
    .await;
    assert_eq!(missing, Err("tasks.preview_unavailable"));

    recorded("1", OLD, &pixel(&secret)[..]).await;
    recorded("2", HEAD, &png).await;
    let page = |commit: &str| {
        let evidence = if commit == OLD { 1 } else { 2 };
        format!("/api/v1/tasks/1/previews/{commit}/{evidence}")
    };
    let image = format!("{}/images/1", page(HEAD));

    // A person with Hub access opens one page with every view of this revision.
    let answer = app
        .request(Method::GET, page(HEAD))
        .with_ip(SERVING_IP)
        .header("accept", "text/html,*/*")
        .header("host", "hub.orbit")
        .header("sec-fetch-site", "cross-site")
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-dest", "document")
        .await;
    assert_eq!(answer.status(), StatusCode::OK, "{}", answer.text());
    let header = |name: &str| answer.headers()[name].to_str().unwrap().to_owned();
    assert_eq!(header("content-type"), "text/html; charset=utf-8");
    assert_eq!(header("cache-control"), "private, no-cache");
    assert!(header("content-security-policy").contains("frame-ancestors 'none'"));
    let html = answer.text();
    for expected in [
        HEAD,
        "Verified",
        "1. /cart · Add an item",
        &format!("<img src=\"{image}\""),
        "web/&lt;b&gt;.css",
    ] {
        assert!(html.contains(expected), "{expected}: {html}");
    }
    assert!(!html.contains(OLD) && !html.contains("<script"), "{html}");
    let shown = app
        .request(Method::GET, image.as_str())
        .with_ip(SERVING_IP)
        .await;
    assert_eq!(shown.status(), StatusCode::OK);
    assert_eq!(shown.headers()["content-type"], "image/png");
    assert_eq!(shown.headers()["cache-control"], "private, no-cache");
    assert_eq!(shown.bytes().as_ref(), png);
    // The image is no page: another site cannot show or probe it.
    let embedded = app
        .request(Method::GET, image.as_str())
        .with_ip(SERVING_IP)
        .header("host", "hub.orbit")
        .header("sec-fetch-site", "cross-site")
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-dest", "document")
        .await;
    assert_eq!(embedded.status(), StatusCode::FORBIDDEN);

    // An old link still opens its own revision and says that a later one replaced it.
    let old: Value = app
        .request(Method::GET, page(OLD))
        .with_ip(SERVING_IP)
        .await
        .json();
    assert_eq!(
        (&old["data"]["commit"], &old["data"]["superseded_by"]),
        (&json!(OLD), &json!(HEAD))
    );

    let proof = {
        let prefix = app.resolve::<AppState>().await.subject_prefix.to_string();
        orbit_ai_forwarder::node_proof(&key, &prefix, "sabre").unwrap()
    };
    let read = async |instance: Option<i64>, uri: &str| {
        let mut request = app.request(Method::GET, uri).with_ip(SABRE);
        if let Some(instance) = instance {
            request = request
                .header(HEADER, instance.to_string())
                .header(NODE_PROOF, &proof);
        }
        let answer = request.await;
        (answer.status(), answer.bytes().to_vec())
    };
    // The reviewer in the task's own Instance reads both, as JSON. Its neighbour on the node and the node itself do not.
    let (status, listed) = read(Some(shop), &page(HEAD)).await;
    assert_eq!(status, StatusCode::OK);
    let listed: Value = serde_json::from_slice(&listed).unwrap();
    assert_eq!(listed["data"]["views"][0]["url"], json!(image));
    assert_eq!(listed["data"]["superseded_by"], Value::Null);
    assert_eq!(
        read(Some(shop), &image).await,
        (StatusCode::OK, png.clone())
    );
    for other in [Some(cafe), None] {
        for uri in [page(HEAD), image.clone()] {
            assert_eq!(
                read(other, &uri).await.0,
                StatusCode::FORBIDDEN,
                "{other:?} {uri}"
            );
        }
    }
    // An Instance reaches nothing else of the task, not even its own.
    assert_eq!(
        read(Some(shop), "/api/v1/tasks/1").await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        read(Some(shop), "/api/v1/tasks/2/previews/x/1").await.0,
        StatusCode::FORBIDDEN
    );
    // Another delivery of the same commit has a result of its own. No link shows the other's view, and none of a mixed pair.
    let twin = pixel(&chunk(b"gAMA", &[0, 0, 0xB1, 0x8F]));
    recorded("3", HEAD, &twin).await;
    let second = format!("/api/v1/tasks/1/previews/{HEAD}/3/images/1");
    assert_eq!(read(Some(shop), &second).await, (StatusCode::OK, twin));
    assert_eq!(
        read(Some(shop), &image).await,
        (StatusCode::OK, png.clone())
    );
    for unknown in [
        format!("/api/v1/tasks/1/previews/{OLD}/2"),
        format!("/api/v1/tasks/1/previews/{OLD}/2/images/1"),
        format!("/api/v1/tasks/1/previews/{HEAD}/x"),
        page(&"3".repeat(40)),
        page("main"),
        format!("{}/images/2", page(HEAD)),
        format!("{}/images/x", page(HEAD)),
    ] {
        assert_eq!(
            read(Some(shop), &unknown).await.0,
            StatusCode::NOT_FOUND,
            "{unknown}"
        );
    }

    // A stored image that is not the recorded one is not served, and everything goes with the task.
    run(
        "UPDATE task_preview_views SET png = x'00' WHERE preview_id = ?1",
        &["2"],
    )
    .await;
    assert_eq!(read(Some(shop), &image).await.0, StatusCode::NOT_FOUND);
    run("DELETE FROM tasks WHERE id = ?1", &["1"]).await;
    let left: Option<i64> = db::sql(
        "SELECT (SELECT COUNT(*) FROM task_previews) + (SELECT COUNT(*) FROM task_preview_views)",
    )
    .unwrap()
    .scalar()
    .await
    .unwrap();
    assert_eq!(left, Some(0));
}
