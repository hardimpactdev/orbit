use laravel::Application;

pub fn testing() -> Application {
    orbit_gateway_test_support::with_routes(
        orbit_gateway_test_support::builder(|_| {}),
        crate::api::routes::routes,
    )
    .create()
}

pub use orbit_gateway_core::app::migrate;

pub fn testing_on(
    path: &std::path::Path,
    key: &str,
    agent: std::sync::Arc<crate::bus::fake::Agent>,
) -> Application {
    orbit_gateway_test_support::with_routes(
        orbit_gateway_test_support::file_builder(path, key, agent),
        crate::api::routes::routes,
    )
    .create()
}
