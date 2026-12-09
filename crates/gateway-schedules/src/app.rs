use crate::AppState;
use laravel::Application;

pub fn testing() -> Application {
    testing_with(|_| {})
}

pub fn testing_with(change: fn(&mut AppState)) -> Application {
    orbit_gateway_test_support::with_routes(
        orbit_gateway_test_support::builder(change),
        crate::api::schedules::routes,
    )
    .create()
}

pub async fn shop_instance() -> i64 {
    crate::db::insert_node("n1", "h", &[], chrono::Utc::now())
        .await
        .unwrap();
    orbit_gateway_test_support::instance_on("n1", "shop", "laravel-app", "active").await
}
