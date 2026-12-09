use crate::AppState;
use laravel::Application;

pub fn testing() -> Application {
    testing_with(|_| {})
}

pub fn testing_with(change: fn(&mut AppState)) -> Application {
    orbit_gateway_test_support::with_routes(orbit_gateway_test_support::builder(change), |api| {
        crate::api::nodes::routes(api);
        crate::api::node_settings::routes(api);
        crate::api::node_access::routes(api);
        crate::api::clusters::routes(api);
        crate::api::vpn::routes(api);
        crate::api::firewall_rules::routes(api);
    })
    .create()
}
