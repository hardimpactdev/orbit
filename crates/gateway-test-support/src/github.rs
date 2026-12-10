//! GitHub App fixtures shared by Gateway resource tests.
use chrono::Utc;
use orbit_gateway_core::db;

pub const TEST_KEY: &str = include_str!("../fixtures/test_app_key.pem");
pub const TEST_KEY_PKCS8: &str = include_str!("../fixtures/test_app_key_pkcs8.pem");

pub async fn store_app(key: &str) {
    store_app_with_secret(key, None).await;
}

pub async fn store_app_with_secret(key: &str, secret: Option<&str>) {
    let identity = db::github::Identity {
        app_id: 77,
        slug: "orbit-acme".into(),
        name: "Orbit Acme".into(),
        owner: "acme".into(),
        owner_type: db::github::OwnerType::Organization,
        url: "https://github.com/apps/orbit-acme".into(),
    };
    assert!(
        db::github::insert_app(&identity, key, secret, None, Utc::now())
            .await
            .expect("valid Gateway test fixture")
    );
}
