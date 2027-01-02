use serde_json::{Value, json};

use super::*;
use crate::config::KeyPair;
use crate::state::{Authority, Websocket};

fn base(http_port: u16, https_port: u16) -> Base {
    Base {
        admin_socket: "/run/orbit-caddy/admin.sock".into(),
        storage: "/var/lib/orbit/caddy".into(),
        http_port,
        https_port,
        varnish_port: orbit_proto::role_settings::DEFAULT_VARNISH_PORT,
        varnish_origin_port: orbit_proto::role_settings::DEFAULT_VARNISH_ORIGIN_PORT,
        authority: None,
        root_sha256: None,
    }
}

fn site(v: Value) -> Site {
    let site: Site = serde_json::from_value(v).unwrap();
    site.check().unwrap();
    site
}

fn state(sites: &[Value]) -> State {
    let mut state = State::default();
    for v in sites {
        let s = site(v.clone());
        state.sites.insert(s.id, s);
    }
    state
}

fn json_of(config: &Config) -> Value {
    serde_json::to_value(config).unwrap()
}

/// The dials of every `reverse_proxy` under `v`, in order.
fn dials(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(o) => {
                if o.get("handler").and_then(Value::as_str) == Some("reverse_proxy") {
                    for u in o["upstreams"].as_array().into_iter().flatten() {
                        out.push(u["dial"].as_str().unwrap().to_owned());
                    }
                }
                o.values().for_each(|v| walk(v, out));
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    walk(v, &mut out);
    out
}

#[test]
fn the_base_names_the_admin_socket_storage_and_ports() {
    let config = json_of(&config(&base(80, 443), &State::default()));
    assert_eq!(
        config["admin"]["listen"],
        "unix//run/orbit-caddy/admin.sock|0600"
    );
    assert_eq!(config["admin"]["config"]["persist"], true);
    assert_eq!(config["storage"]["root"], "/var/lib/orbit/caddy");
    assert_eq!(config["apps"]["http"]["http_port"], 80);
    assert_eq!(config["apps"]["http"]["https_port"], 443);
    assert_eq!(
        config["apps"]["http"]["servers"]["orbit"]["listen"],
        json!([":443"])
    );
    // No coexistence port: loopback is not trusted and there is no loopback HTTP server.
    assert!(config["apps"]["http"]["servers"]["orbit"]["trusted_proxies"].is_null());
    assert!(config["apps"]["http"]["servers"]["orbit_http"].is_null());
    // Access logs never reach the default log.
    assert_eq!(
        config["logging"]["logs"]["default"]["exclude"],
        json!(["http.log.access"])
    );
    // The local authority never touches the host's trust store.
    assert_eq!(
        config["apps"]["pki"]["certificate_authorities"]["orbit"],
        json!({"name": "Orbit", "install_trust": false})
    );
}

#[test]
fn coexistence_ports_trust_loopback_and_serve_private_sites_on_loopback_http() {
    let st = state(&[
        json!({"id": 42, "domain": "nckrtl.alt", "publication": "private", "upstream": "http://10.253.2.15:8080"}),
        json!({"id": 43, "domain": "shop.example", "publication": "public", "upstream": "http://10.253.2.16:8080"}),
    ]);
    let config = json_of(&config(&base(8480, 8444), &st));
    let servers = &config["apps"]["http"]["servers"];
    assert_eq!(config["apps"]["http"]["http_port"], 8480);
    assert_eq!(config["apps"]["http"]["https_port"], 8444);
    assert_eq!(servers["orbit"]["listen"], json!([":8444"]));
    assert_eq!(
        servers["orbit"]["trusted_proxies"],
        json!({"source": "static", "ranges": ["127.0.0.1/32", "::1/128"]})
    );
    let http = &servers["orbit_http"];
    assert_eq!(http["listen"], json!([":8480"]));
    // Only the private site answers plain HTTP, and only to loopback: everyone else is redirected.
    let routes = http["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0]["@id"], "route-42-http");
    let inner = &routes[0]["handle"][0]["routes"];
    assert_eq!(
        inner[0]["match"][0]["not"][0]["remote_ip"]["ranges"],
        json!(["127.0.0.1", "::1"])
    );
    assert_eq!(inner[0]["handle"][0]["status_code"], 301);
    assert_eq!(dials(&routes[0]), vec!["10.253.2.15:8080"]);
}

#[test]
fn public_sites_use_acme_and_private_sites_the_internal_authority() {
    let st = state(&[
        json!({"id": 1, "domain": "docs.orbit", "publication": "private", "upstream": "http://127.0.0.1:9000"}),
        json!({"id": 2, "domain": "shop.example", "publication": "public", "upstream": "https://api.example"}),
        json!({"id": 3, "domain": "*.old.test", "publication": "private", "upstream": "http://127.0.0.1:9001"}),
        json!({"id": 4, "domain": "a.old.test", "publication": "public", "upstream": "http://127.0.0.1:9002"}),
    ]);
    let config = json_of(&config(&base(80, 443), &st));
    // Public names first, with no issuer: Caddy's ACME issuers. Then private names, from the internal authority.
    assert_eq!(
        config["apps"]["tls"]["automation"]["policies"],
        json!([
            {"subjects": ["a.old.test", "shop.example"], "issuers": [
                {"module": "acme", "ca": "https://acme-v02.api.letsencrypt.org/directory"}
            ]},
            {"subjects": ["docs.orbit", "*.old.test"], "issuers": [{"module": "internal", "ca": "orbit"}]},
        ])
    );
    let routes = config["apps"]["http"]["servers"]["orbit"]["routes"]
        .as_array()
        .unwrap();
    // A name before the wildcard that covers it.
    let order: Vec<&str> = routes.iter().map(|r| r["@id"].as_str().unwrap()).collect();
    assert_eq!(order, ["route-4", "route-1", "route-2", "route-3"]);
    // An https upstream speaks TLS to its port 443; every proxy streams and skips the node's egress proxy.
    let shop = &routes[2]["handle"][0]["routes"][0]["handle"][0];
    assert_eq!(shop["upstreams"], json!([{"dial": "api.example:443"}]));
    assert_eq!(
        shop["transport"],
        json!({"protocol": "http", "network_proxy": {"from": "none"}, "read_timeout": 3_600_000_000_000_u64,
            "response_header_timeout": 3_600_000_000_000_u64, "tls": {}})
    );
    assert_eq!(shop["flush_interval"], -1);
}

#[test]
fn the_fleet_authority_signs_private_sites() {
    let mut b = base(80, 443);
    b.authority = Some(Authority {
        root: KeyPair {
            certificate: "/var/lib/orbit/pki/root.crt".into(),
            private_key: None,
            format: "pem_file".into(),
        },
        intermediate: Some(KeyPair {
            certificate: "/var/lib/orbit/pki/intermediate.crt".into(),
            private_key: Some("/var/lib/orbit/pki/intermediate.key".into()),
            format: "pem_file".into(),
        }),
    });
    let st = state(&[json!({
        "id": 8, "domain": "shop.example", "publication": "public", "upstream": "https://shop.prod"
    })]);
    let config = json_of(&config(&b, &st));
    assert_eq!(
        config["apps"]["pki"]["certificate_authorities"]["orbit"],
        json!({
            "name": "Orbit",
            "install_trust": false,
            "root": {"certificate": "/var/lib/orbit/pki/root.crt", "format": "pem_file"},
            "intermediate": {"certificate": "/var/lib/orbit/pki/intermediate.crt",
                "private_key": "/var/lib/orbit/pki/intermediate.key", "format": "pem_file"},
        })
    );
    let proxy = &config["apps"]["http"]["servers"]["orbit"]["routes"][0]["handle"][0]["routes"][0]
        ["handle"][0];
    assert_eq!(proxy["upstreams"], json!([{"dial": "shop.prod:443"}]));
    assert_eq!(
        proxy["headers"]["request"]["set"]["Host"],
        json!(["shop.prod"])
    );
    assert_eq!(proxy["transport"]["tls"]["server_name"], "shop.prod");
    assert_eq!(
        proxy["transport"]["tls"]["ca"]["pem_files"],
        json!(["/var/lib/orbit/pki/root.crt"])
    );
}

#[test]
fn restricted_proxy_passes_caddys_client_ip_to_plausible() {
    let mut b = base(80, 443);
    b.authority = Some(Authority {
        root: KeyPair {
            certificate: "/var/lib/orbit/pki/root.crt".into(),
            private_key: None,
            format: "pem_file".into(),
        },
        intermediate: None,
    });
    let sites = state(&[json!({
        "id": 8, "domain": "analytics.shop.example", "publication": "public",
        "upstream": "https://10.44.0.9:443",
        "restricted_proxy": {"tls_server_name": "analytics.orbit", "paths": ["/js/*", "/api/event"]},
    })]);
    let config = json_of(&config(&b, &sites));
    let proxy = &config["apps"]["http"]["servers"]["orbit"]["routes"][0]["handle"][0]["routes"][0]
        ["handle"][0];
    assert_eq!(
        proxy["headers"]["request"],
        json!({
            "set": {"Host": ["analytics.orbit"], "X-Plausible-IP": ["{http.vars.client_ip}"]},
            "delete": [
                "X-Orbit-Forwarded-Peer", "X-Orbit-Forwarded-Proto",
                "CF-Connecting-IP", "B-Forwarded-For", "Forwarded",
            ],
        })
    );
}

#[test]
fn private_https_ip_proxy_sends_route_domain_as_host_and_sni() {
    let b = base(80, 443);
    let sites = state(&[json!({
        "id": 9, "domain": "swamp.orbit", "publication": "private",
        "upstream": "https://10.44.0.15:9417",
    })]);
    let config = json_of(&config(&b, &sites));
    let proxy = &config["apps"]["http"]["servers"]["orbit"]["routes"][0]["handle"][0]["routes"][0]
        ["handle"][0];
    assert_eq!(proxy["upstreams"], json!([{"dial": "10.44.0.15:9417"}]));
    assert_eq!(
        proxy["headers"]["request"]["set"]["Host"],
        json!(["swamp.orbit"])
    );
    assert_eq!(proxy["transport"]["tls"]["server_name"], "swamp.orbit");
    assert!(proxy["transport"]["tls"]["ca"].is_null());
}

#[test]
fn private_production_sites_admit_loopback_health_checks_beside_cluster_traffic() {
    let b = base(80, 443);
    let mut st = state(&[json!({
        "id": 8, "domain": "shop.prod", "publication": "private", "release": 5
    })]);
    st.clusters.insert(
        1,
        orbit_proto::cluster::Config {
            member_sources: vec!["192.168.6.1".into()],
            ..Default::default()
        },
    );
    let config = json_of(&config(&b, &st));
    let routes = &config["apps"]["http"]["servers"]["orbit"]["routes"][0]["handle"][0]["routes"];
    assert_eq!(
        routes[0]["match"][0]["not"][0]["remote_ip"]["ranges"],
        json!(["192.168.6.1", "127.0.0.0/8", "::1"])
    );
    assert_eq!(routes[0]["handle"][0]["status_code"], 421);
}

#[test]
fn the_merge_keeps_a_sleeping_swap_and_a_live_release() {
    let b = base(80, 443);
    let mut st = state(&[
        json!({"id": 1, "domain": "dev.orbit", "publication": "private", "upstream": "http://10.0.3.7:8080", "instance_id": 7}),
        json!({"id": 2, "domain": "shop.orbit", "publication": "private", "release": 12}),
        json!({"id": 3, "domain": "new.orbit", "publication": "private", "release": 13}),
        json!({"id": 4, "domain": "api.orbit", "publication": "private", "upstream": "http://10.0.9.9:80"}),
    ]);
    let awake = config(&b, &st);
    st.sleeping.insert(7, Dial::unix("/run/orbit/wake.sock"));
    st.releases.insert(12, Dial::http("10.0.4.2:8080"));
    let config_json = json_of(&config(&b, &st));
    let routes = &config_json["apps"]["http"]["servers"]["orbit"]["routes"];
    let by_id = |id: &str| {
        routes
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["@id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(dials(&by_id("route-1")), vec!["unix//run/orbit/wake.sock"]);
    assert_eq!(dials(&by_id("route-2")), vec!["10.0.4.2:8080"]);
    let mut sleeping_live = st.clone();
    let dial = Dial::unix("/run/orbit/wake.sock");
    sleeping_live.sleeping.insert(12, dial.clone());
    let strips_marker = |state: &State| {
        let site = &state.sites[&2];
        let dial = upstream(state, site).unwrap();
        let Handler::ReverseProxy(handler) = proxy(site, &dial, state, None, None) else {
            panic!("expected release proxy");
        };
        handler
            .headers
            .unwrap()
            .request
            .delete
            .iter()
            .any(|name| name == orbit_proto::ingress::EDGE_REFRESH_HEADER)
    };
    assert!(strips_marker(&st));
    assert!(!strips_marker(&sleeping_live));
    assert_eq!(
        upstream(&sleeping_live, &sleeping_live.sites[&2]),
        Some(dial)
    );
    assert_eq!(dials(&by_id("route-4")), vec!["10.0.9.9:80"]);
    let mut st_awake = st.clone();
    st_awake.sleeping.clear();
    let awake_config = config(&b, &st_awake);
    assert_eq!(
        without_handlers(&config(&b, &st), &[1]),
        without_handlers(&awake_config, &[1]),
    );
    assert_ne!(awake_config, config(&b, &st));
    assert_ne!(
        awake,
        config(&b, &st),
        "the first release replaces the 503 handler"
    );
    let unreleased = &by_id("route-3")["handle"][0]["routes"][0]["handle"][0];
    assert_eq!(unreleased["handler"], "static_response");
    assert_eq!(unreleased["status_code"], 503);
}

#[test]
fn caddy_counts_requests_per_host_and_writes_no_access_log() {
    let st = state(&[
        json!({"id": 4, "domain": "shop.orbit", "publication": "private",
        "upstream": "http://10.0.3.7:8080", "instance_id": 7}),
    ]);
    let config = json_of(&config(&base(80, 443), &st));
    assert_eq!(config["apps"]["http"]["metrics"], json!({"per_host": true}));
    assert_eq!(
        config["logging"]["logs"],
        json!({"default": {"exclude": ["http.log.access"]}})
    );
    let server = &config["apps"]["http"]["servers"]["orbit"];
    assert!(server["logs"].is_null());
    // The site is one proxy: no wake handler, no marker matcher.
    let inner = &server["routes"][0]["handle"][0]["routes"];
    assert_eq!(inner.as_array().unwrap().len(), 1);
    assert!(inner[0]["match"].is_null());
    assert_eq!(dials(inner), vec!["10.0.3.7:8080"]);
}

/// The requests to a Route are counted by this handler, so a site has it once, whatever else it does.
#[test]
fn every_site_consists_of_one_counted_handler() {
    let mut st = state(&[
        json!({"id": 1, "domain": "shop.orbit", "publication": "private",
            "upstream": "http://10.0.3.7:8080", "instance_id": 7}),
        json!({"id": 2, "domain": "shop.example", "publication": "public", "upstream": "https://shop.prod",
            "edge_cache": {"purge_token": "0123456789abcdef0123456789abcdef"}}),
    ]);
    st.clusters.insert(
        1,
        orbit_proto::cluster::Config {
            member_sources: vec!["10.0.0.8".into()],
            router_sources: vec!["10.44.0.0/24".into()],
            proxies: vec![orbit_proto::cluster::Proxy {
                domain: "feature-a.shop.test".into(),
                upstream: "10.0.0.4:443".into(),
                route: None,
                certificate: None,
            }],
            direct_clients: vec![],
        },
    );
    let base = Base {
        authority: fleet_authority().authority,
        ..base(8480, 8443)
    };
    let config = json_of(&config(&base, &st));
    let servers = &config["apps"]["http"]["servers"];
    let mut sites = 0;
    for server in [SITES, LOOPBACK_HTTP] {
        for route in servers[server]["routes"].as_array().unwrap() {
            let [handler] = &route["handle"].as_array().unwrap()[..] else {
                panic!("{route}")
            };
            assert_eq!(handler["handler"], SITE_HANDLER);
            let inside = handler["routes"].to_string();
            assert!(!inside.contains(&format!("\"{SITE_HANDLER}\"")), "{route}");
            sites += 1;
        }
    }
    assert_eq!(sites, 4, "three sites, and the private one on loopback too");
}

#[test]
fn the_websocket_role_adds_its_listener() {
    let websocket = Websocket {
        listener: Some(Listener {
            hostname: "reverb.orbit".into(),
            binds: vec!["10.0.0.7".parse().unwrap(), "10.253.0.1".parse().unwrap()],
            port: 8443,
            upstream: 8790,
        }),
    };
    let st = State {
        websocket,
        ..State::default()
    };
    let config = json_of(&config(&base(80, 443), &st));
    let servers = &config["apps"]["http"]["servers"];
    let listener = &servers["websocket"];
    assert_eq!(
        listener["listen"],
        json!(["10.0.0.7:8443", "10.253.0.1:8443"])
    );
    assert_eq!(
        listener["routes"][0]["match"],
        json!([{"host": ["reverb.orbit"]}])
    );
    let inner = &listener["routes"][0]["handle"][0]["routes"];
    assert_eq!(inner[0]["match"], json!([{"path": ["/internal/*"]}]));
    assert_eq!(inner[0]["handle"][0]["status_code"], 403);
    assert_eq!(dials(&inner[1]), vec!["127.0.0.1:8790"]);
    // Reverb is local: the node's egress proxy never carries it.
    assert_eq!(
        inner[1]["handle"][0]["transport"],
        json!({"protocol": "http", "network_proxy": {"from": "none"}})
    );
    // The listener's name comes from the internal authority.
    assert_eq!(
        config["apps"]["tls"]["automation"]["policies"],
        json!([{"subjects": ["reverb.orbit"], "issuers": [{"module": "internal", "ca": "orbit"}]}])
    );
}

#[test]
fn only_handler_changes_are_patchable() {
    let b = base(80, 443);
    let mut st = state(&[
        json!({"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "http://10.0.0.2:8080"}),
        json!({"id": 2, "domain": "b.orbit", "publication": "private", "upstream": "http://10.0.0.3:8080"}),
    ]);
    let before = config(&b, &st);
    let mut retarget = st.clone();
    retarget.sites.get_mut(&1).unwrap().upstream = Some("http://10.0.0.9:8080".into());
    let after = config(&b, &retarget);
    assert_ne!(before, after);
    assert_eq!(
        without_handlers(&before, &[1]),
        without_handlers(&after, &[1])
    );
    assert_eq!(site_objects(&after, 1).len(), 1);
    // A new domain changes the TLS policy too.
    st.sites.get_mut(&1).unwrap().domain = "c.orbit".into();
    assert_ne!(
        without_handlers(&before, &[1]),
        without_handlers(&config(&b, &st), &[1])
    );
}

#[test]
fn trusted_proxy_strictness_serializes_as_an_integer_on_both_listeners() {
    let sites = state(&[json!({
        "id": 8, "domain": "protected.orbit", "publication": "private",
        "upstream": "http://127.0.0.1:13000",
        "authorization": {"hub": "10.44.0.7:8080", "path": "/api/v1/example/authorize"}
    })]);
    let behind_front = json_of(&config(&base(8480, 8443), &sites));
    let servers = &behind_front["apps"]["http"]["servers"];
    assert_eq!(servers["orbit"]["trusted_proxies_strict"], json!(1));
    assert_eq!(servers["orbit_http"]["trusted_proxies_strict"], json!(1));

    let standalone = json_of(&config(&base(80, 443), &sites));
    assert!(
        standalone["apps"]["http"]["servers"]["orbit"]
            .get("trusted_proxies_strict")
            .is_none()
    );
}

/// The fleet Mailpit on a node that serves the websocket role too, so its Caddy ports are open to every network.
#[test]
fn a_site_for_one_network_refuses_other_visitors_on_every_listener() {
    let mut sites = state(&[
        json!({"id": 8, "domain": "mailpit.orbit", "publication": "private",
            "upstream": "http://127.0.0.1:8026", "clients": ["10.44.0.0/24"]}),
        json!({"id": 9, "domain": "app.orbit", "publication": "private",
            "upstream": "http://10.0.0.3:8080"}),
    ]);
    sites.websocket.listener = Some(crate::Listener {
        hostname: "reverb.orbit".into(),
        binds: vec!["10.44.0.17".parse().unwrap()],
        port: 8444,
        upstream: 8790,
    });
    let config = json_of(&config(&base(8480, 8443), &sites));
    let servers = &config["apps"]["http"]["servers"];
    let refusal = json!([{"not": [{"client_ip": {"ranges": ["10.44.0.0/24"]}}]}]);
    let route = |server: &str, id: &str| -> Vec<serde_json::Value> {
        let routes = servers[server]["routes"].as_array().unwrap();
        let route = routes.iter().find(|r| r["@id"] == id).unwrap();
        route["handle"][0]["routes"].as_array().unwrap().clone()
    };
    // Direct HTTPS: refused before anything is proxied.
    let https = route("orbit", "route-8");
    assert_eq!(https[0]["match"], refusal);
    assert_eq!(https[0]["handle"][0]["abort"], true);
    assert_eq!(https[1]["handle"][0]["handler"], "reverse_proxy");
    // Behind the front web server: only loopback connects, and its visitor is checked, never its own word alone.
    let loopback = route("orbit_http", "route-8-http");
    assert_eq!(loopback[1]["match"], refusal);
    for server in ["orbit", "orbit_http"] {
        assert_eq!(servers[server]["trusted_proxies_strict"], json!(1));
    }
    // Another site on the node is served as before.
    assert_eq!(
        route("orbit", "route-9")[0]["handle"][0]["handler"],
        "reverse_proxy"
    );
}

/// A Cluster rule narrows which connections reach a site that names its own networks. The visitor each one brings still
/// has to come from those networks: a Router also admits visitors from members' earlier LAN addresses.
#[test]
fn a_cluster_rule_never_widens_a_sites_own_networks() {
    let sites = state(&[
        json!({"id": 8, "domain": "mailpit.orbit", "publication": "private",
            "upstream": "http://127.0.0.1:8026", "clients": ["10.44.0.0/24"]}),
        json!({"id": 9, "domain": "app.orbit", "publication": "private",
            "upstream": "http://10.0.0.3:8080"}),
    ]);
    let first = |cluster: Option<serde_json::Value>, id: &str| {
        let mut sites = sites.clone();
        if let Some(cluster) = cluster {
            let cluster = serde_json::from_value(cluster).unwrap();
            sites.clusters.insert(1, cluster);
        }
        let config = json_of(&config(&base(8480, 8443), &sites));
        let server = &config["apps"]["http"]["servers"]["orbit"];
        assert_eq!(server["trusted_proxies_strict"], json!(1));
        let routes = server["routes"].as_array().unwrap();
        let route = routes.iter().find(|r| r["@id"] == id).unwrap();
        route["handle"][0]["routes"][0].clone()
    };
    let visitors = json!({"ranges": ["10.44.0.0/24"]});
    let from = |ranges: &[&str]| json!({"remote_ip": {"ranges": ranges}, "client_ip": visitors});
    // The Router's own host, which it names by its address in the site's networks.
    let router_host = json!({
        "remote_ip": {"ranges": ["10.44.0.16", "192.168.6.16"]},
        "header": {"X-Forwarded-For": ["10.44.0.16"]},
    });

    let routers = json!(["10.44.0.16", "192.168.6.16"]);
    let member = json!({"member_sources": routers, "router_sources": [], "proxies": []});
    let routed = first(Some(member.clone()), "route-8");
    assert_eq!(
        routed["match"],
        json!([{"not": [from(&["10.44.0.16", "192.168.6.16", "127.0.0.0/8", "::1"]), router_host]}])
    );
    assert_eq!(routed["handle"][0]["status_code"], 421);
    // The member's other sites keep the rule they had.
    assert_eq!(
        first(Some(member), "route-9")["match"],
        json!([{"not": [{"remote_ip": {"ranges": ["10.44.0.16", "192.168.6.16", "127.0.0.0/8", "::1"]}}]}])
    );

    // Direct mode: exactly the policy's clients, and none while it is empty.
    let policy = |members: &serde_json::Value, clients: serde_json::Value| {
        json!({"member_sources": members, "router_sources": [], "proxies": [], "direct_clients": [
            {"domain": "mailpit.orbit", "clients": clients},
            {"domain": "app.orbit", "clients": ["0.0.0.0/0", "::/0"]}]})
    };
    let proved = first(Some(policy(&json!([]), json!(["10.44.0.0/24"]))), "route-8");
    assert_eq!(
        proved["match"],
        json!([{"not": [from(&["10.44.0.0/24", "127.0.0.0/8", "::1"])]}])
    );
    assert_eq!(proved["handle"][0]["status_code"], 403);
    let denied = first(Some(policy(&json!([]), json!([]))), "route-8");
    assert_eq!(
        denied["match"],
        json!([{"not": [from(&["127.0.0.0/8", "::1"])]}])
    );
    // Through a cutover both paths work, for the same visitors.
    let both = first(Some(policy(&routers, json!(["10.44.0.0/24"]))), "route-8");
    assert_eq!(
        both["match"],
        json!([{"not": [
            from(&["10.44.0.16", "192.168.6.16", "10.44.0.0/24", "127.0.0.0/8", "::1"]),
            router_host,
        ]}])
    );

    // No Cluster, one without a rule for the member, and the Router's own site.
    let open = json!({"member_sources": [], "router_sources": [], "proxies": []});
    let router = json!({"member_sources": [], "router_sources": ["10.44.0.0/24", "192.168.6.40"], "proxies": []});
    for cluster in [None, Some(open), Some(router)] {
        let unruled = first(cluster, "route-8");
        assert_eq!(
            unruled["match"],
            json!([{"not": [{"client_ip": visitors}]}])
        );
        assert_eq!(unruled["handle"][0]["abort"], true);
    }
}

#[test]
fn client_networks_are_private_and_narrower_than_everything() {
    let site = |extra: serde_json::Value| {
        let mut site = json!({"id": 8, "domain": "mailpit.orbit", "publication": "private",
            "upstream": "http://127.0.0.1:8026"});
        site.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value::<crate::Site>(site).unwrap().check()
    };
    assert!(site(json!({"clients": ["10.44.0.0/24"]})).is_ok());
    for bad in [
        "0.0.0.0/0",
        "::/0",
        "10.44.0.1",
        "wireguard",
        "10.44.0.0/33",
    ] {
        assert!(site(json!({"clients": [bad]})).is_err(), "{bad}");
    }
    assert!(site(json!({"clients": ["10.44.0.0/24"], "publication": "public"})).is_err());
}

#[test]
fn a_protected_private_proxy_checks_the_original_peer_before_proxying() {
    let sites = state(&[json!({
        "id": 8, "domain": "protected.orbit", "publication": "private",
        "upstream": "http://127.0.0.1:13000",
        "authorization": {"hub": "10.44.0.7:8080", "path": "/api/v1/example/authorize"}
    })]);
    let config = json_of(&config(&base(80, 443), &sites));
    let routes = &config["apps"]["http"]["servers"]["orbit"]["routes"][0]["handle"][0]["routes"];
    let check = &routes[0]["handle"][0];
    assert_eq!(
        check["rewrite"],
        json!({"method": "GET", "uri": "/api/v1/example/authorize"})
    );
    assert_eq!(
        check["headers"]["request"]["set"]["Host"],
        json!(["10.44.0.7:8080"])
    );
    assert_eq!(
        check["headers"]["request"]["set"]["X-Orbit-Forwarded-Peer"],
        json!(["{http.vars.client_ip}"])
    );
    assert_eq!(
        check["headers"]["request"]["delete"],
        json!(["Authorization", "Cookie", "Origin", "Sec-Fetch-Site"])
    );
    assert_eq!(
        check["handle_response"][0]["match"]["status_code"],
        json!([2])
    );
    assert_eq!(check["upstreams"][0]["dial"], "10.44.0.7:8080");
    let proxy = &routes[1]["handle"][0];
    assert_eq!(proxy["upstreams"][0]["dial"], "127.0.0.1:13000");
    assert_eq!(
        proxy["headers"]["request"]["delete"],
        json!(["X-Orbit-Forwarded-Peer", "X-Orbit-Forwarded-Proto"])
    );
}

/// The Hub's order is decoded before the agent acts on it, so a site it cannot protect never reaches a configuration.
#[test]
fn a_protected_site_needs_a_valid_hub() {
    let order = |authorization: Value| {
        serde_json::from_value::<Site>(json!({
            "id": 8, "domain": "protected.orbit", "publication": "private",
            "upstream": "http://127.0.0.1:13000", "authorization": authorization
        }))
    };
    let path = "/api/v1/example/authorize";
    let current = json!({"hub": "10.44.0.7:8080", "path": path});
    let site = order(current.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(&site).unwrap()["authorization"],
        current
    );
    for (authorization, reason) in [
        (json!({"path": path}), "missing field `hub`"),
        (json!({"hub": null, "path": path}), "invalid type"),
        (
            json!({"hub": "not an address", "path": path}),
            "invalid socket address",
        ),
        (json!({"hub": "10.44.0.7:8080"}), "missing field `path`"),
    ] {
        let error = order(authorization).unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
    }
}

#[test]
fn public_production_proxy_dials_local_cluster_member_and_members_trust_router() {
    let mut b = base(80, 443);
    b.authority = Some(Authority {
        root: KeyPair {
            certificate: "/var/lib/orbit/pki/root.crt".into(),
            private_key: None,
            format: "pem_file".into(),
        },
        intermediate: None,
    });
    let mut router_state = state(&[json!({
        "id": 42, "domain": "shop.example", "publication": "public", "upstream": "https://shop-alt.prod"
    })]);
    router_state.clusters.insert(
        2,
        orbit_proto::cluster::Config {
            member_sources: vec![],
            router_sources: vec!["10.44.0.0/24".into(), "10.0.0.8".into()],
            proxies: vec![orbit_proto::cluster::Proxy {
                domain: "shop-alt.prod".into(),
                upstream: "10.0.0.4:8443".into(),
                route: None,
                certificate: None,
            }],
            direct_clients: vec![],
        },
    );
    let router_cfg = json_of(&config(&b, &router_state));
    let route_42 = router_cfg["apps"]["http"]["servers"]["orbit"]["routes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["@id"] == "route-42")
        .unwrap();
    let proxy = &route_42["handle"][0]["routes"][0]["handle"][0];
    assert_eq!(proxy["upstreams"], json!([{"dial": "10.0.0.4:8443"}]));
    assert_eq!(
        proxy["headers"]["request"]["set"]["Host"],
        json!(["shop-alt.prod"])
    );
    assert_eq!(proxy["transport"]["tls"]["server_name"], "shop-alt.prod");
    assert!(router_cfg["apps"]["http"]["servers"]["orbit"]["trusted_proxies"].is_null());

    let mut member_state = state(&[json!({
        "id": 55, "domain": "shop-alt.prod", "publication": "private", "release": 58
    })]);
    member_state.clusters.insert(
        2,
        orbit_proto::cluster::Config {
            member_sources: vec!["10.0.0.8".into(), "10.44.0.16".into()],
            router_sources: vec![],
            proxies: vec![],
            direct_clients: vec![],
        },
    );
    let member_cfg = json_of(&config(&base(8080, 8443), &member_state));
    assert_eq!(
        member_cfg["apps"]["http"]["servers"]["orbit"]["trusted_proxies"],
        json!({
            "source": "static",
            "ranges": ["10.0.0.8", "10.44.0.16", "127.0.0.1/32", "::1/128"]
        })
    );
    assert!(
        member_cfg["apps"]["http"]["servers"]["orbit"]
            .get("trusted_proxies_strict")
            .is_none()
    );
}

/// The Hub judges by the same rules where a proxy leads (`firewall::exposures`, `Records::dial`).
#[test]
fn only_an_unrestricted_production_proxy_dials_the_cluster_member() {
    let shop = |id: u8, publication: &str, upstream: &str| {
        json!({"id": id, "domain": format!("s{id}.example"), "publication": publication,
            "upstream": upstream})
    };
    let mut restricted = shop(4, "public", "https://shop.prod");
    restricted["restricted_proxy"] = json!({"tls_server_name": "stats.orbit", "paths": ["/js/*"]});
    let mut router = state(&[
        shop(1, "public", "https://shop.prod"),
        shop(2, "private", "https://shop.prod:9443"),
        shop(3, "public", "http://shop.prod"),
        restricted,
        shop(5, "public", "https://a.wild.prod"),
        shop(6, "public", "https://shop.prod."),
    ]);
    let proxy = |domain: &str| orbit_proto::cluster::Proxy {
        domain: domain.into(),
        upstream: "10.0.0.4:8443".into(),
        route: None,
        certificate: None,
    };
    let cluster = orbit_proto::cluster::Config {
        proxies: vec![proxy("shop.prod"), proxy("*.wild.prod")],
        ..Default::default()
    };
    router.clusters.insert(2, cluster);
    let config = json_of(&config(&fleet_authority(), &router));
    let routes = config["apps"]["http"]["servers"]["orbit"]["routes"]
        .as_array()
        .unwrap();
    for (id, dial, name) in [
        (1, "10.0.0.4:8443", json!("shop.prod")),
        (2, "10.0.0.4:8443", json!("shop.prod")),
        (3, "shop.prod:80", Value::Null),
        (4, "shop.prod:443", json!("stats.orbit")),
        (5, "a.wild.prod:443", json!("a.wild.prod")),
        (6, "shop.prod.:443", Value::Null),
    ] {
        let id = format!("route-{id}");
        let route = routes.iter().find(|r| r["@id"] == id.as_str()).unwrap();
        let inner = route["handle"][0]["routes"].as_array().unwrap();
        let mut handlers = inner.iter().map(|route| &route["handle"][0]);
        let proxy = handlers.find(|h| h["handler"] == "reverse_proxy").unwrap();
        assert_eq!(proxy["upstreams"], json!([{"dial": dial}]), "{id}");
        assert_eq!(proxy["transport"]["tls"]["server_name"], name, "{id}");
    }
}

#[test]
fn the_metrics_listener_only_exposes_metrics_for_the_scraper_and_awake_routed_instances() {
    let mut state = state(&[
        json!({"id": 1, "domain": "dev.orbit", "publication": "private",
            "instance_id": 7, "upstream": "http://10.0.0.7:8080"}),
        json!({"id": 2, "domain": "alias.orbit", "publication": "private",
            "instance_id": 7, "upstream": "http://10.0.0.7:8080"}),
        json!({"id": 3, "domain": "sleeping.orbit", "publication": "private",
            "instance_id": 8, "upstream": "http://10.0.0.8:8080"}),
        json!({"id": 4, "domain": "live.prod", "publication": "private", "release": 9}),
        json!({"id": 5, "domain": "sleeping.prod", "publication": "private", "release": 10}),
        json!({"id": 6, "domain": "pending.prod", "publication": "private", "release": 11}),
        json!({"id": 7, "domain": "proxy.orbit", "publication": "private",
            "upstream": "http://10.0.0.13:8080"}),
    ]);
    for id in [9, 10, 12] {
        state
            .releases
            .insert(id, Dial::http(format!("10.0.0.{id}:8080")));
    }
    for id in [8, 10] {
        state
            .sleeping
            .insert(id, Dial::unix("/run/orbit/wake.sock"));
    }
    let base = base(80, 443);
    assert!(
        !config(&base, &state)
            .apps
            .http
            .servers
            .contains_key(METRICS)
    );
    state.metrics_listener = Some(MetricsListener {
        scraper: "10.44.0.12".parse().unwrap(),
        port: crate::state::METRICS_PORT,
    });
    let config = json_of(&config(&base, &state));
    let servers = &config["apps"]["http"]["servers"];
    assert_eq!(
        servers[METRICS],
        json!({
            "listen": [":19101"],
            "automatic_https": {"disable": true},
            "routes": [
                {
                    "match": [{"not": [{"remote_ip": {"ranges": ["10.44.0.12/32"]}}]}],
                    "handle": [{"handler": "static_response", "abort": true}]
                },
                {
                    "match": [{"path": ["/metrics"]}],
                    "handle": [{"handler": "metrics"}],
                    "terminal": true
                },
                {
                    "match": [{"path": ["/frankenphp/7"]}],
                    "handle": [
                        {"handler": "rewrite", "uri": "/metrics"},
                        {"handler": "reverse_proxy", "upstreams": [{"dial": "10.0.0.7:19180"}],
                            "transport": {"protocol": "http", "network_proxy": {"from": "none"}}}
                    ],
                    "terminal": true
                },
                {
                    "match": [{"path": ["/frankenphp/9"]}],
                    "handle": [
                        {"handler": "rewrite", "uri": "/metrics"},
                        {"handler": "reverse_proxy", "upstreams": [{"dial": "10.0.0.9:19180"}],
                            "transport": {"protocol": "http", "network_proxy": {"from": "none"}}}
                    ],
                    "terminal": true
                },
                {
                    "handle": [{"handler": "static_response", "status_code": 404}],
                    "terminal": true
                }
            ]
        })
    );
    assert!(servers[SITES]["automatic_https"].is_null());
    assert_eq!(
        config["admin"]["listen"],
        "unix//run/orbit-caddy/admin.sock|0600"
    );
}

fn fleet_authority() -> Base {
    let mut b = base(80, 443);
    b.authority = Some(Authority {
        root: KeyPair {
            certificate: "/var/lib/orbit/pki/root.crt".into(),
            private_key: None,
            format: "pem_file".into(),
        },
        intermediate: None,
    });
    b
}

#[test]
fn a_router_only_obtains_certificates_for_the_names_it_serves() {
    let mut st = state(&[json!({
        "id": 1, "domain": "local.orbit", "publication": "private", "upstream": "http://10.0.0.2:8080"
    })]);
    st.clusters.insert(
        1,
        orbit_proto::cluster::Config {
            member_sources: vec![],
            router_sources: vec!["10.44.0.0/24".into()],
            proxies: vec![orbit_proto::cluster::Proxy {
                domain: "shop.prod".into(),
                upstream: "10.0.0.4:443".into(),
                route: None,
                certificate: None,
            }],
            direct_clients: vec![],
        },
    );
    let config = json_of(&config(&fleet_authority(), &st));
    // One finite list of names, never on demand: a client cannot make Caddy mint a certificate for any other name.
    assert_eq!(
        config["apps"]["tls"]["automation"]["policies"],
        json!([{"subjects": ["local.orbit", "shop.prod"],
            "issuers": [{"module": "internal", "ca": "orbit"}]}])
    );
    let server = &config["apps"]["http"]["servers"]["orbit"];
    assert!(server.get("tls_connection_policies").is_none());
    let hosts: Vec<&Value> = server["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|route| &route["match"][0]["host"])
        .collect();
    assert_eq!(hosts, [&json!(["local.orbit"]), &json!(["shop.prod"])]);
    assert!(config["apps"]["http"]["servers"]["orbit_http"].is_null());
}

#[test]
fn a_node_in_several_clusters_admits_every_clusters_router() {
    let mut st = state(&[json!({
        "id": 8, "domain": "shop.prod", "publication": "private", "release": 5
    })]);
    for (id, router) in [(1, "10.0.0.8"), (2, "10.0.1.8")] {
        st.clusters.insert(
            id,
            orbit_proto::cluster::Config {
                router_sources: vec![router.into(), "10.44.0.0/24".into()],
                ..Default::default()
            },
        );
    }
    let config = json_of(&config(&base(80, 443), &st));
    let routes = &config["apps"]["http"]["servers"]["orbit"]["routes"][0]["handle"][0]["routes"];
    assert_eq!(
        routes[0]["match"][0]["not"][0]["remote_ip"]["ranges"],
        json!(["10.0.0.8", "10.44.0.0/24", "10.0.1.8", "127.0.0.0/8", "::1"])
    );
    assert_eq!(routes[0]["handle"][0]["status_code"], 421);
}

#[test]
fn edge_cached_public_route_fronts_varnish_and_serves_origin_loopback() {
    let mut b = fleet_authority();
    b.varnish_port = 16081;
    b.varnish_origin_port = 16083;
    let mut st = state(&[json!({
        "id": 41,
        "domain": "nckrtl.com",
        "publication": "public",
        "upstream": "https://nckrtl.prod",
        "edge_cache": {"purge_token": "0123456789abcdef0123456789abcdef"},
    })]);
    st.clusters.insert(
        2,
        orbit_proto::cluster::Config {
            router_sources: vec!["10.0.0.8".into()],
            proxies: vec![orbit_proto::cluster::Proxy {
                domain: "nckrtl.prod".into(),
                upstream: "10.0.0.10:8443".into(),
                route: None,
                certificate: None,
            }],
            ..Default::default()
        },
    );
    let check_id = uuid::Uuid::nil();
    st.ingress_checks.insert(41, check_id);

    let cfg = config(&b, &st);
    let rendered = json_of(&cfg);
    let servers = &rendered["apps"]["http"]["servers"];

    // Outer HTTPS route: ingress check -> authenticated purge -> 404 fallback -> Varnish proxy.
    let outer = &servers["orbit"]["routes"][0];
    assert_eq!(outer["@id"], "route-41");
    let sub = outer["handle"][0]["routes"].as_array().unwrap();
    assert_eq!(sub.len(), 4);
    assert_eq!(
        sub[0]["match"][0]["path"],
        json!([format!("{}/*", ingress_check_path(check_id))])
    );
    assert_eq!(sub[0]["handle"][0]["status_code"], 204);

    assert_eq!(sub[1]["match"][0]["method"], json!(["POST"]));
    assert_eq!(
        sub[1]["match"][0]["path"],
        json!([orbit_proto::ingress::EDGE_CACHE_PURGE_PATH])
    );
    assert_eq!(
        sub[1]["match"][0]["header"][orbit_proto::ingress::EDGE_CACHE_PURGE_TOKEN_HEADER],
        json!(["0123456789abcdef0123456789abcdef"])
    );
    assert_eq!(sub[1]["terminal"], true);
    let purge_proxy = &sub[1]["handle"][0];
    assert_eq!(
        purge_proxy["upstreams"],
        json!([{"dial": "127.0.0.1:16081"}])
    );
    assert_eq!(
        purge_proxy["rewrite"],
        json!({"method": "PURGE", "uri": "/"})
    );
    assert_eq!(
        purge_proxy["headers"]["request"]["set"]
            [orbit_proto::ingress::EDGE_CACHE_INTERNAL_PURGE_HEADER],
        json!(["1"])
    );
    assert_eq!(
        purge_proxy["headers"]["request"]["set"][orbit_proto::ingress::EDGE_CACHE_SITE_HEADER],
        json!(["nckrtl.com"])
    );
    assert!(
        purge_proxy["headers"]["request"]["delete"]
            .as_array()
            .unwrap()
            .contains(&json!(orbit_proto::ingress::EDGE_CACHE_PURGE_TOKEN_HEADER))
    );

    assert_eq!(sub[2]["handle"][0]["status_code"], 404);
    assert_eq!(sub[2]["terminal"], true);

    let varnish_proxy = &sub[3]["handle"][0];
    assert_eq!(
        varnish_proxy["upstreams"],
        json!([{"dial": "127.0.0.1:16081"}])
    );
    assert_eq!(
        varnish_proxy["headers"]["request"]["set"]["Host"],
        json!(["nckrtl.com"])
    );
    let deleted = varnish_proxy["headers"]["request"]["delete"]
        .as_array()
        .unwrap();
    assert!(deleted.contains(&json!(
        orbit_proto::ingress::EDGE_CACHE_INTERNAL_PURGE_HEADER
    )));
    assert!(deleted.contains(&json!(orbit_proto::ingress::EDGE_CACHE_SITE_HEADER)));
    assert!(deleted.contains(&json!(orbit_proto::ingress::EDGE_CACHE_PURGE_TOKEN_HEADER)));

    // Loopback origin server: Varnish dials 127.0.0.1:16083, Caddy dials the real upstream with Fleet CA.
    let origin_server = &servers[EDGE_CACHE_ORIGIN];
    assert_eq!(origin_server["listen"], json!(["127.0.0.1:16083"]));
    assert_eq!(origin_server["automatic_https"]["disable"], true);
    assert_eq!(
        origin_server["trusted_proxies"],
        json!({"source": "static", "ranges": ["127.0.0.1/32", "::1/128"]})
    );
    let origin_route = &origin_server["routes"][0];
    assert_eq!(origin_route["@id"], "route-41-origin");
    assert_eq!(origin_route["match"], json!([{"host": ["nckrtl.com"]}]));
    let origin_proxy = &origin_route["handle"][0];
    assert_eq!(
        origin_proxy["upstreams"],
        json!([{"dial": "10.0.0.10:8443"}])
    );
    assert_eq!(
        origin_proxy["headers"]["request"]["set"]["Host"],
        json!(["nckrtl.prod"])
    );
    assert_eq!(
        origin_proxy["headers"]["request"]["set"]["X-Forwarded-Host"],
        json!(["nckrtl.com"])
    );
    assert_eq!(
        origin_proxy["headers"]["request"]["set"]["X-Forwarded-Proto"],
        json!(["https"])
    );
    assert_eq!(
        origin_proxy["transport"]["tls"]["server_name"],
        "nckrtl.prod"
    );
    assert_eq!(
        origin_proxy["transport"]["tls"]["ca"]["pem_files"],
        json!(["/var/lib/orbit/pki/root.crt"])
    );

    // Patchability: rotating the token or switching upstream only touches route-41 and route-41-origin handlers.
    assert_eq!(site_objects(&cfg, 41).len(), 2);
    let mut rotated = st.clone();
    rotated.sites.get_mut(&41).unwrap().edge_cache = Some(orbit_proto::ingress::EdgeCache {
        purge_token: "fedcba9876543210fedcba9876543210".into(),
    });
    assert_eq!(
        without_handlers(&cfg, &[41]),
        without_handlers(&config(&b, &rotated), &[41])
    );
    let mut retargeted = st.clone();
    retargeted.sites.get_mut(&41).unwrap().upstream = Some("https://other.prod".into());
    assert_eq!(
        without_handlers(&cfg, &[41]),
        without_handlers(&config(&b, &retargeted), &[41])
    );

    // Disabling edge_cache removes the edge_cache_origin server, forcing a full reload.
    let mut disabled = st;
    disabled.sites.get_mut(&41).unwrap().edge_cache = None;
    let disabled_cfg = config(&b, &disabled);
    assert!(
        !disabled_cfg
            .apps
            .http
            .servers
            .contains_key(EDGE_CACHE_ORIGIN)
    );
    assert_ne!(
        without_handlers(&cfg, &[41]),
        without_handlers(&disabled_cfg, &[41])
    );
}

fn direct_policy(domain: &str, clients: &[&str]) -> orbit_proto::cluster::DirectClients {
    orbit_proto::cluster::DirectClients {
        domain: domain.into(),
        clients: clients.iter().map(|c| (*c).into()).collect(),
    }
}

/// A member of Cluster 1 behind Router `10.0.0.8`, serving `shop.orbit` and `other.orbit`, with `direct`.
fn direct_member(
    base: &Base,
    member_sources: &[&str],
    direct: Vec<orbit_proto::cluster::DirectClients>,
) -> Value {
    let mut st = state(&[
        json!({"id": 1, "domain": "shop.orbit", "publication": "private", "upstream": "http://10.0.3.7:8080"}),
        json!({"id": 2, "domain": "other.orbit", "publication": "private", "upstream": "http://10.0.3.8:8080"}),
        json!({"id": 3, "domain": "shop.example", "publication": "public", "upstream": "http://10.0.3.9:8080"}),
    ]);
    st.clusters.insert(
        1,
        orbit_proto::cluster::Config {
            member_sources: member_sources.iter().map(|s| (*s).into()).collect(),
            direct_clients: direct,
            ..Default::default()
        },
    );
    json_of(&config(base, &st))
}

fn site_routes_of(config: &Value, id: &str) -> Vec<Value> {
    config["apps"]["http"]["servers"]["orbit"]["routes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["@id"] == id)
        .unwrap()["handle"][0]["routes"]
        .as_array()
        .unwrap()
        .clone()
}

fn in_range(ip: std::net::IpAddr, range: &str) -> bool {
    let (net, prefix) = range.split_once('/').unwrap_or((range, ""));
    let net: std::net::IpAddr = net.parse().unwrap();
    let bits = |ip: std::net::IpAddr| match ip {
        std::net::IpAddr::V4(v4) => (u128::from(u32::from(v4)) << 96, 32),
        std::net::IpAddr::V6(v6) => (u128::from(v6), 128),
    };
    let ((a, family), (b, other)) = (bits(ip), bits(net));
    if family != other {
        return false;
    }
    let prefix: u32 = if prefix.is_empty() {
        family
    } else {
        prefix.parse().unwrap()
    };
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    };
    a & mask == b & mask
}

/// Caddy's client IP: the leftmost `X-Forwarded-For` address only when the peer is a trusted proxy.
fn client_ip(config: &Value, peer: &str, forwarded_for: Option<&str>) -> std::net::IpAddr {
    let peer: std::net::IpAddr = peer.parse().unwrap();
    let trusted = config["apps"]["http"]["servers"]["orbit"]["trusted_proxies"]["ranges"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|r| in_range(peer, r.as_str().unwrap()));
    match forwarded_for {
        Some(xff) if trusted => xff.split(',').next().unwrap().trim().parse().unwrap(),
        _ => peer,
    }
}

/// The site's direct-client decision as Caddy makes it: the matcher reads only the connection's peer address
/// (`remote_ip`). `forwarded_for` is the client's `X-Forwarded-For`, which must never change the decision.
fn direct_access(
    config: &Value,
    id: &str,
    peer: &str,
    forwarded_for: Option<&str>,
) -> orbit_proto::cluster::Access {
    let _ = forwarded_for;
    let peer: std::net::IpAddr = peer.parse().unwrap();
    for route in site_routes_of(config, id) {
        let handler = &route["handle"][0];
        if handler["headers"][orbit_proto::cluster::DIRECT_ACCESS_HEADER].is_null() {
            continue;
        }
        let matcher = &route["match"][0];
        assert!(matcher.get("client_ip").is_none(), "{matcher}");
        let ranges = matcher["not"][0]["remote_ip"]["ranges"].as_array().unwrap();
        assert_eq!(matcher["not"][0].as_object().unwrap().len(), 1, "{matcher}");
        if !ranges.iter().any(|r| in_range(peer, r.as_str().unwrap())) {
            assert_eq!(handler["status_code"], 403);
            return orbit_proto::cluster::Access::Denied;
        }
    }
    orbit_proto::cluster::Access::Allowed
}

#[test]
fn direct_clients_reach_only_their_own_private_site() {
    use orbit_proto::cluster::Access::{Allowed, Denied};
    let config = direct_member(
        &base(80, 443),
        &["10.0.0.8"],
        vec![direct_policy(
            "shop.orbit",
            &["192.168.1.0/24", "10.44.0.20"],
        )],
    );
    assert_eq!(
        direct_access(&config, "route-1", "192.168.1.50", None),
        Allowed
    );
    assert_eq!(
        direct_access(&config, "route-1", "10.44.0.20", None),
        Allowed
    );
    assert_eq!(
        direct_access(&config, "route-1", "192.168.2.50", None),
        Denied
    );
    // The Router's proxy and the node's own health checks still pass.
    assert_eq!(direct_access(&config, "route-1", "10.0.0.8", None), Allowed);
    assert_eq!(
        direct_access(&config, "route-1", "127.0.0.1", None),
        Allowed
    );
    assert_eq!(direct_access(&config, "route-1", "::1", None), Allowed);
    // Another private site keeps the legacy Router-only refusal: no direct client reaches it.
    let other = site_routes_of(&config, "route-2");
    assert_eq!(
        other[0]["match"][0]["not"][0]["remote_ip"]["ranges"],
        json!(["10.0.0.8", "127.0.0.0/8", "::1"])
    );
    assert_eq!(other[0]["handle"][0]["status_code"], 421);
    // Public ingress is untouched.
    let public = site_routes_of(&config, "route-3");
    assert!(
        public.iter().all(|r| r.get("match").is_none()),
        "{public:?}"
    );
}

#[test]
fn direct_clients_never_become_trusted_proxies() {
    for base in [base(80, 443), base(8080, 8443)] {
        let config = direct_member(
            &base,
            &["10.0.0.8"],
            vec![direct_policy("shop.orbit", &["192.168.1.0/24"])],
        );
        for server in ["orbit", "orbit_http"] {
            let ranges = &config["apps"]["http"]["servers"][server]["trusted_proxies"]["ranges"];
            if ranges.is_null() {
                continue;
            }
            assert!(
                !ranges
                    .as_array()
                    .unwrap()
                    .contains(&json!("192.168.1.0/24")),
                "{server}: {ranges}"
            );
            assert!(ranges.as_array().unwrap().contains(&json!("10.0.0.8")));
        }
    }
    // Without member sources, direct clients still add no proxy trust.
    let config = direct_member(
        &base(80, 443),
        &[],
        vec![direct_policy("shop.orbit", &["192.168.1.0/24"])],
    );
    assert!(config["apps"]["http"]["servers"]["orbit"]["trusted_proxies"].is_null());
}

#[test]
fn a_direct_clients_forwarded_for_header_is_not_trusted() {
    use orbit_proto::cluster::Access::{Allowed, Denied};
    let config = direct_member(
        &base(80, 443),
        &["10.0.0.8"],
        vec![direct_policy("shop.orbit", &["192.168.1.50"])],
    );
    // An outsider claiming to forward for an admitted client is still refused.
    assert_eq!(
        direct_access(&config, "route-1", "203.0.113.9", Some("192.168.1.50")),
        Denied
    );
    assert_eq!(
        direct_access(&config, "route-1", "203.0.113.9", Some("10.0.0.8")),
        Denied
    );
    // An admitted direct client cannot pass another address off as its client IP.
    assert_eq!(
        direct_access(&config, "route-1", "192.168.1.50", Some("10.0.0.8")),
        Allowed
    );
    assert_eq!(
        client_ip(&config, "192.168.1.50", Some("10.0.0.8, 127.0.0.1")),
        "192.168.1.50".parse::<std::net::IpAddr>().unwrap()
    );
    // Only the Router's forwarded header counts.
    assert_eq!(
        client_ip(&config, "10.0.0.8", Some("192.168.9.9")),
        "192.168.9.9".parse::<std::net::IpAddr>().unwrap()
    );
}

#[test]
fn empty_or_invalid_direct_clients_fail_closed() {
    use orbit_proto::cluster::Access::{Allowed, Denied};
    for member in [&["10.0.0.8"][..], &[][..]] {
        for clients in [
            &[][..],
            &["192.168.1.0/33"][..],
            &["192.168.1.50", "lan"][..],
        ] {
            let config = direct_member(
                &base(80, 443),
                member,
                vec![direct_policy("shop.orbit", clients)],
            );
            assert_eq!(
                direct_access(&config, "route-1", "192.168.1.50", None),
                Denied,
                "{member:?} {clients:?}"
            );
            assert_eq!(
                direct_access(&config, "route-1", "203.0.113.9", None),
                Denied
            );
            assert_eq!(
                direct_access(&config, "route-1", "127.0.0.1", None),
                Allowed
            );
        }
    }
    // One empty entry for the site denies, even beside another Cluster's admitting entry.
    let mut st = state(&[
        json!({"id": 1, "domain": "shop.orbit", "publication": "private",
        "upstream": "http://10.0.3.7:8080"}),
    ]);
    for (id, clients) in [(1, &["192.168.1.50"][..]), (2, &[][..])] {
        st.clusters.insert(
            id,
            orbit_proto::cluster::Config {
                direct_clients: vec![direct_policy("shop.orbit", clients)],
                ..Default::default()
            },
        );
    }
    let config = json_of(&config(&base(80, 443), &st));
    assert_eq!(
        direct_access(&config, "route-1", "192.168.1.50", None),
        Denied
    );
}

#[test]
fn empty_member_sources_without_direct_clients_keep_allowing_direct_access() {
    let legacy = |direct| direct_member(&base(80, 443), &[], direct);
    let config = legacy(Vec::new());
    for id in ["route-1", "route-2"] {
        let routes = site_routes_of(&config, id);
        assert!(
            routes.iter().all(|r| r.get("match").is_none()),
            "{routes:?}"
        );
    }
    assert!(config["apps"]["http"]["servers"]["orbit"]["trusted_proxies"].is_null());
    // A policy for another site, or a wildcard that covers this one, changes nothing here.
    let scoped = legacy(vec![
        direct_policy("other.orbit", &[]),
        direct_policy("*.orbit", &[]),
    ]);
    assert_eq!(
        site_routes_of(&scoped, "route-1"),
        site_routes_of(&config, "route-1")
    );
    assert_eq!(
        direct_access(&scoped, "route-2", "203.0.113.9", None),
        orbit_proto::cluster::Access::Denied
    );
}

fn certificate(name: &str) -> Value {
    json!({"chain": format!("{name} chain"), "key": format!("{name} key")})
}

/// The Hub's certificate replaces the node's own for that one name: who may visit, the upstream and all other names stay.
#[test]
fn a_public_certificate_changes_only_what_its_private_name_presents() {
    let plain = [
        json!({"id": 1, "domain": "shop.orbit", "publication": "private", "upstream": "http://10.0.0.5:80"}),
        json!({"id": 2, "domain": "tool.example.com", "publication": "private", "upstream": "http://127.0.0.1:9000"}),
        json!({"id": 3, "domain": "www.example.com", "publication": "public", "upstream": "http://10.0.0.6:80"}),
    ];
    let mut trusted = plain.clone();
    trusted[1]["certificate"] = certificate("tool");
    let before = json_of(&config(&base(80, 443), &state(&plain)));
    let mut after = json_of(&config(&base(80, 443), &state(&trusted)));

    assert!(before["apps"]["tls"].get("certificates").is_none());
    assert_eq!(
        before["apps"]["tls"]["automation"]["policies"][1]["subjects"],
        json!(["shop.orbit", "tool.example.com"])
    );
    assert_eq!(
        after["apps"]["tls"]["certificates"],
        json!({"load_pem": [{"certificate": "tool chain", "key": "tool key"}]})
    );
    assert_eq!(
        after["apps"]["tls"]["automation"]["policies"][1],
        json!({"subjects": ["shop.orbit"], "issuers": [{"module": "internal", "ca": "orbit"}]})
    );
    after["apps"]["tls"] = before["apps"]["tls"].clone();
    assert_eq!(after, before);
}

/// The Router presents the certificate, and its own way to the member stays under the Fleet Root CA.
#[test]
fn a_router_presents_a_public_certificate_and_still_checks_the_member_against_the_fleet_root() {
    let mut b = base(80, 443);
    b.authority = Some(Authority {
        root: KeyPair {
            certificate: "/var/lib/orbit/pki/root.crt".into(),
            private_key: None,
            format: "pem_file".into(),
        },
        intermediate: None,
    });
    let router = |certificate: Option<Value>| {
        let mut state = State::default();
        let proxy = |domain: &str, certificate| orbit_proto::cluster::Proxy {
            domain: domain.into(),
            upstream: "10.0.0.4:443".into(),
            route: None,
            certificate,
        };
        state.clusters.insert(
            2,
            orbit_proto::cluster::Config {
                router_sources: vec!["10.44.0.0/24".into()],
                proxies: vec![
                    proxy("shop.prod", None),
                    proxy(
                        "tool.example.com",
                        certificate.map(|c| serde_json::from_value(c).unwrap()),
                    ),
                ],
                ..orbit_proto::cluster::Config::default()
            },
        );
        json_of(&config(&b, &state))
    };
    let (before, after) = (router(None), router(Some(certificate("tool"))));
    assert_eq!(after["apps"]["http"], before["apps"]["http"]);
    let routes = &after["apps"]["http"]["servers"]["orbit"]["routes"];
    let upstream = &routes[1]["handle"][0]["routes"][1]["handle"][0]["transport"]["tls"];
    assert_eq!(upstream["server_name"], "tool.example.com");
    assert_eq!(
        upstream["ca"]["pem_files"],
        json!(["/var/lib/orbit/pki/root.crt"])
    );
    assert_eq!(
        after["apps"]["tls"]["certificates"]["load_pem"][0]["key"],
        "tool key"
    );
    assert_eq!(
        after["apps"]["tls"]["automation"]["policies"][0]["subjects"],
        json!(["shop.prod"])
    );
}
