use crate::AppState;
use laravel::{Application, foundation::ApplicationBuilder};

pub fn testing() -> Application {
    testing_builder(|_| {}).create()
}

pub fn testing_builder(
    change: impl Fn(&mut AppState) + Clone + Send + Sync + 'static,
) -> ApplicationBuilder {
    orbit_gateway_test_support::with_routes(
        orbit_gateway_test_support::builder(change),
        crate::api::tools::routes,
    )
}
