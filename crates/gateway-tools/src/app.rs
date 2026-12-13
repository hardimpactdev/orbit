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

/// [`testing`] with `https://gateway.orbit` as the Gateway's agent-asset origin.
pub fn testing_with_origin() -> Application {
    testing_builder(|_| {})
        .with_config(|config, _| {
            config.set(
                orbit_gateway_core::release_assets::AssetOrigin::parse("https://gateway.orbit")
                    .expect("test origin"),
            );
        })
        .create()
}
