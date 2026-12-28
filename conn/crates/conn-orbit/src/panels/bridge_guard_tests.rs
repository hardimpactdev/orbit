//! The shared `2P-2` guard: grant, registered origin and numeric source, every spelling of a
//! credential endpoint, the Hub by name, address and routing header, and the resolver guard.
//! Conn Desktop's `api_send_guard_tests` run the same guard through its bridge end to end.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde_json::json;

use super::*;

const HUB_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 1));

fn hub() -> HubIdentity {
    HubIdentity::fixed(&["https://hub.orbit", "https://[fd00::1]"], &[HUB_IP])
}

#[test]
fn a_configured_hub_is_guarded_beside_the_default_one() {
    let hub = HubIdentity::configured(Some("https://hub.example.com"));
    assert_eq!(hub.display_name(), "hub.example.com");
    assert!(hub.is_name("Hub.Example.com.") && hub.is_name("hub.orbit"));
    let default = HubIdentity::configured(None);
    assert_eq!(default.display_name(), "hub.orbit");
    assert!(!default.is_name("hub.example.com"));

    // An address needs no lookup: its credential endpoints are refused, its other ones relayed.
    let hub = HubIdentity::configured(Some("http://10.44.0.9:8080"));
    let url = |path: &str| format!("http://10.44.0.9:8080/api/v1/{path}");
    assert!(matches!(
        screened(&hub, &url("github/token"), &[]),
        Screening::Hub(Err(_))
    ));
    assert_eq!(
        screened(&hub, &url("pull-requests"), &[]),
        Screening::Hub(Ok(()))
    );
}

fn screened(hub: &HubIdentity, url: &str, headers: &[(&str, &str)]) -> Screening {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(screen_destination(url, headers.iter().copied(), hub))
}

fn refused(operation: &'static str) -> Screening {
    Screening::Hub(Err(Refusal { operation }))
}

fn panel(fields: serde_json::Value) -> OrbitPanelDescriptor {
    let mut row = json!({
        "id": "tasks",
        "name": "Tasks",
        "url": "https://tasks.orbit/app",
        "orbitProject": "orbit",
        "orbitProjectId": 3,
        "platforms": ["mobile"],
        "capabilities": [CAPABILITY_API_SEND],
    });
    for (key, value) in fields.as_object().expect("fields") {
        row[key] = value.clone();
    }
    serde_json::from_value(row).expect("panel row")
}

#[test]
fn bridge_guard_binds_a_granted_numeric_panel_at_its_registered_origin() {
    let panel = panel(json!({}));
    assert_eq!(
        check_binding(&panel, "https://tasks.orbit/app", "https://tasks.orbit"),
        Ok("https://tasks.orbit".to_owned())
    );
    // A preview route at the registered origin keeps the bridge.
    let preview = panel_with_preview("https://tasks.orbit/feature");
    assert_eq!(
        check_binding(
            &preview,
            " https://tasks.orbit/feature ",
            "https://tasks.orbit"
        ),
        Ok("https://tasks.orbit".to_owned())
    );
}

fn panel_with_preview(preview: &str) -> OrbitPanelDescriptor {
    panel(json!({ "previewUrl": preview }))
}

#[test]
fn bridge_guard_refuses_a_page_without_grant_source_route_or_origin() {
    let route = "https://tasks.orbit/app";
    let origin = "https://tasks.orbit";
    for capabilities in [
        json!([]),
        json!(["conn.rpc.read", "orbit.retired", "API.SEND"]),
    ] {
        assert_eq!(
            check_binding(
                &panel(json!({ "capabilities": capabilities })),
                route,
                origin
            ),
            Err(BindingRefusal::NotGranted),
            "{capabilities}"
        );
    }
    for id in [json!(null), json!(0), json!(-4)] {
        assert_eq!(
            check_binding(&panel(json!({ "orbitProjectId": id })), route, origin),
            Err(BindingRefusal::NoNumericSource),
            "{id}"
        );
    }
    assert_eq!(
        check_binding(&panel(json!({})), "https://tasks.orbit/other", origin),
        Err(BindingRefusal::RouteChanged)
    );
    // A preview route at another origin is not registered, even though the page runs it.
    let elsewhere = panel_with_preview("https://feat.tasks.orbit/app");
    assert_eq!(
        check_binding(
            &elsewhere,
            "https://feat.tasks.orbit/app",
            "https://feat.tasks.orbit"
        ),
        Err(BindingRefusal::UnregisteredOrigin)
    );
    let plain_http = panel(json!({ "url": "http://tasks.orbit/app" }));
    assert_eq!(
        check_binding(&plain_http, "http://tasks.orbit/app", "http://tasks.orbit"),
        Err(BindingRefusal::UnregisteredOrigin)
    );
    for committed in [
        "https://tasks.orbit:8443",
        "http://tasks.orbit",
        "null",
        "",
        "https://evil.test",
    ] {
        assert_eq!(
            check_binding(&panel(json!({})), route, committed),
            Err(BindingRefusal::OriginMismatch),
            "{committed}"
        );
    }
}

#[test]
fn bridge_guard_matches_every_spelling_of_a_credential_endpoint() {
    for spelling in [
        "/api/v1/github/token",
        "/API/V1/GitHub/Token",
        "//api//v1/github/token/",
        "/api/v1/./github/x/../token",
        "/api/v1/github%2Ftoken",
        "/api/v1/github%252Ftoken",
        "/api\\v1\\github\\token",
    ] {
        assert_eq!(
            hub_credential_endpoint(spelling).map(|entry| entry.operation),
            Some("github-token"),
            "{spelling}"
        );
    }
    assert_eq!(
        hub_credential_endpoint("/api/v1/conn/environments/env-7/session")
            .map(|entry| entry.operation),
        Some("conn-environment-session")
    );
    for allowed in [
        "/api/v1/tasks",
        "/api/v1/github",
        "/api/v2/github/token",
        "/github/token",
        "/api/v1/conn/environments/session",
    ] {
        assert_eq!(hub_credential_endpoint(allowed), None, "{allowed}");
    }
    let operations: std::collections::HashSet<_> = HUB_CREDENTIAL_ENDPOINTS
        .iter()
        .map(|entry| entry.operation)
        .collect();
    assert_eq!(operations.len(), HUB_CREDENTIAL_ENDPOINTS.len(), "unique");
}

#[test]
fn bridge_guard_screens_the_hub_by_name_address_and_routing_header() {
    let hub = hub();
    let token = "/api/v1/github/token";
    for base in [
        "https://hub.orbit",
        "https://HUB.ORBIT.",
        "http://hub.orbit:8080",
        "https://10.44.0.1",
        "https://[::ffff:10.44.0.1]",
        "https://0x0a.44.0.1",
        "https://[fd00::1]:8443",
    ] {
        assert_eq!(
            screened(&hub, &format!("{base}{token}"), &[]),
            refused("github-token"),
            "{base}"
        );
    }
    assert_eq!(
        screened(&hub, "https://hub.orbit/api/v1/tasks", &[]),
        Screening::Hub(Ok(()))
    );
    assert_eq!(
        screened(&hub, &format!("https://example.com{token}"), &[]),
        Screening::Elsewhere
    );
    assert_eq!(screened(&hub, "not a url", &[]), Screening::Elsewhere);

    let loopback = format!("http://127.0.0.1:9{token}");
    for (name, value) in [
        ("Host", "hub.orbit:443"),
        (" X-Forwarded-Host ", "example.com, hub.orbit"),
        ("Forwarded", "for=10.0.0.1;host=\"hub.orbit\""),
        ("Referer", "https://10.44.0.1/"),
    ] {
        assert_eq!(
            screened(&hub, &loopback, &[(name, value)]),
            refused("github-token"),
            "{name}: {value}"
        );
    }
    assert_eq!(
        screened(
            &hub,
            &loopback,
            &[("Host", "example.com"), ("Accept", "hub.orbit")]
        ),
        Screening::Elsewhere
    );
    for name in [
        "Host",
        ":authority",
        "ORIGIN",
        " referer",
        "Forwarded",
        "X-Forwarded-Proto",
    ] {
        assert!(is_routing_header(name), "{name}");
    }
    assert!(!is_routing_header("Accept"));
}

/// The Hub still answers at its former host, so a credential request there is refused with no Hub
/// address known at all: a cold start whose lookups failed must not let it through.
#[test]
fn bridge_guard_screens_the_former_hub_host_without_any_lookup() {
    let hub = HubIdentity::fixed(&["https://hub.orbit"], &[]);
    assert!(hub.addresses.lock().expect("addresses").is_empty());
    let token = "/api/v1/github/token";
    let shouted = FORMER_HUB_HOST.to_uppercase();
    for base in [
        format!("https://{FORMER_HUB_HOST}"),
        format!("https://{shouted}."),
        format!("http://{FORMER_HUB_HOST}:8080"),
    ] {
        assert_eq!(
            screened(&hub, &format!("{base}{token}"), &[]),
            refused("github-token"),
            "{base}"
        );
        assert_eq!(
            screened(&hub, &format!("{base}/api/v1/tasks"), &[]),
            Screening::Hub(Ok(())),
            "{base}"
        );
    }
    let elsewhere = format!("https://example.com{token}");
    for (name, value) in [
        ("Host", format!("{FORMER_HUB_HOST}:443")),
        (
            "X-Forwarded-Host",
            format!("example.com, {FORMER_HUB_HOST}"),
        ),
        (
            "Forwarded",
            format!("for=10.0.0.1;host=\"{FORMER_HUB_HOST}\""),
        ),
        ("Referer", format!("https://{FORMER_HUB_HOST}/")),
    ] {
        assert_eq!(
            screened(&hub, &elsewhere, &[(name, value.as_str())]),
            refused("github-token"),
            "{name}: {value}"
        );
    }
    let longer = format!("https://{FORMER_HUB_HOST}.example{token}");
    assert_eq!(screened(&hub, &longer, &[]), Screening::Elsewhere);

    // Every identity a client builds knows the host, and no identity is named after it.
    for hub in [
        HubIdentity::default(),
        HubIdentity::configured(None),
        HubIdentity::configured(Some("https://hub.example.com")),
        HubIdentity::resolving(&["https://hub.orbit"]),
        HubIdentity::fixed(&[], &[]),
    ] {
        assert!(hub.is_name(FORMER_HUB_HOST), "{hub:?}");
        assert_ne!(hub.display_name(), FORMER_HUB_HOST);
    }
    // Once addresses are known, the host is one of the Hub's own, not an alias of it.
    let hub = Arc::new(self::hub());
    assert!(hub.address_guard()(FORMER_HUB_HOST, &[HUB_IP]).is_ok());
}

#[test]
fn bridge_guard_resolver_refuses_another_name_for_a_hub_address() {
    let hub = Arc::new(hub());
    let guard = hub.address_guard();
    assert!(guard("hub.orbit", &[HUB_IP]).is_ok());
    assert!(guard("Hub.Orbit.", &[HUB_IP]).is_ok());
    let refusal = guard("alias.test", &[HUB_IP]).expect_err("an alias");
    assert!(refusal.contains("resolves to the Orbit Hub"), "{refusal}");
    let mapped = IpAddr::V6(Ipv4Addr::new(10, 44, 0, 1).to_ipv6_mapped());
    assert!(guard("alias.test", &[mapped]).is_err());
    assert!(guard("example.test", &[IpAddr::V6(Ipv6Addr::LOCALHOST)]).is_ok());
    assert!(guard("example.test", &[]).is_ok());
}

#[test]
fn bridge_guard_client_never_follows_a_redirect_and_names_alias_refusals() {
    let hub = Arc::new(hub());
    assert!(bridge_http_client(&hub).is_ok());
    #[derive(Debug)]
    struct Wrapper(HubAliasRefusal);
    impl fmt::Display for Wrapper {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("connect")
        }
    }
    impl std::error::Error for Wrapper {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }
    assert!(is_hub_alias_refusal(&Wrapper(HubAliasRefusal("x".into()))));
    assert!(!is_hub_alias_refusal(&std::io::Error::other("other")));
    assert_eq!(
        format!("{:?}", bridge_redirect_policy()),
        format!("{:?}", reqwest::redirect::Policy::none())
    );
}
