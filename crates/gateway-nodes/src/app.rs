use crate::AppState;
use laravel::Application;

pub fn testing() -> Application {
    testing_with(|_| {})
}

pub fn testing_with(change: fn(&mut AppState)) -> Application {
    orbit_gateway_test_support::with_routes(
        orbit_gateway_test_support::builder(move |state| {
            state.hooks.refresh_vpn_peers = Some(|s| Box::pin(crate::vpn::refresh_peers(s)));
            state.hooks.sync_macos_lan_peers =
                Some(|s, node| Box::pin(crate::vpn::sync_macos_lan_peers_for(s, node)));
            change(state);
        }),
        |api| {
            crate::api::nodes::routes(api);
            crate::api::node_settings::routes(api);
            crate::api::node_access::routes(api);
            crate::api::clusters::routes(api);
            crate::api::vpn::routes(api);
            crate::api::firewall_rules::routes(api);
        },
    )
    .create()
}
