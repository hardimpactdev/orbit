use serde_json::{Value, json};

use super::*;
use crate::caddy::config::KeyPair;
use crate::caddy::state::{Authority, Websocket};

fn base(http_port: u16, https_port: u16) -> Base {
    Base {
        admin_socket: "/run/orbit-caddy/admin.sock".into(),
        storage: "/var/lib/orbit/caddy".into(),
        http_port,
        https_port,
        upstreams: "/var/lib/orbit/caddy/upstreams".into(),
        production: "/var/lib/orbit/production".into(),
        authority: None,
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
        "unix//run/orbit-caddy/admin.sock"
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
        json!({"id": 42, "domain": "nckrtl.omega", "publication": "private", "upstream": "http://10.253.2.15:8080"}),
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
            {"subjects": ["a.old.test", "shop.example"]},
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
    let config = json_of(&config(&b, &State::default()));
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
    // An Instance's address stays out of the configuration: Caddy reads it from the site's or the Instance's file.
    assert_eq!(
        dials(&by_id("route-1")),
        vec!["{file./var/lib/orbit/caddy/upstreams/route-1}"]
    );
    assert_eq!(
        dials(&by_id("route-2")),
        vec!["{file./var/lib/orbit/production/12/upstream}"]
    );
    assert_eq!(dials(&by_id("route-4")), vec!["10.0.9.9:80"]);
    for address in ["10.0.4.2", "10.0.3.7", "wake.sock"] {
        assert!(!config_json.to_string().contains(address), "{address}");
    }
    // So a sleep changes no configuration: only the site's file.
    let mut st_awake = st.clone();
    st_awake.sleeping.clear();
    assert_eq!(config(&b, &st_awake), config(&b, &st));
    assert_ne!(
        awake,
        config(&b, &st),
        "the first release adds its file dial"
    );
    // Before its first release a production site answers 503.
    let unreleased = &by_id("route-3")["handle"][0]["routes"][0]["handle"][0];
    assert_eq!(unreleased["handler"], "static_response");
    assert_eq!(unreleased["status_code"], 503);
    // The files hold the merge: the sleeping swap first, then the live release or the Gateway's URL.
    assert_eq!(
        upstream_files(&b, &st),
        BTreeMap::from([
            (
                "/var/lib/orbit/caddy/upstreams/route-1".to_owned(),
                "unix//run/orbit/wake.sock".to_owned()
            ),
            (
                "/var/lib/orbit/production/12/upstream".to_owned(),
                "10.0.4.2:8080".to_owned()
            ),
        ])
    );
    assert_eq!(
        upstream_files(&b, &st_awake)["/var/lib/orbit/caddy/upstreams/route-1"],
        "10.0.3.7:8080"
    );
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
    assert_eq!(
        dials(inner),
        vec!["{file./var/lib/orbit/caddy/upstreams/route-4}"]
    );
}

#[test]
fn the_websocket_role_adds_its_listener_and_registry_servers() {
    let websocket = Websocket {
        registry: Some(Registry {
            port: 8791,
            certificate: "/etc/orbit/websocket-registry/registry.crt".into(),
            key: "/etc/orbit/websocket-registry/registry.key".into(),
            root: "/var/lib/orbit/websocket-registry".into(),
            runtime_socket: "/run/orbit/websocket-runtime.sock".into(),
        }),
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
    // The listener's name comes from the internal authority.
    assert_eq!(
        config["apps"]["tls"]["automation"]["policies"],
        json!([{"subjects": ["reverb.orbit"], "issuers": [{"module": "internal", "ca": "orbit"}]}])
    );
    let registry = &servers["websocket_registry"];
    assert_eq!(registry["listen"], json!(["127.0.0.1:8791"]));
    assert_eq!(
        registry["routes"][0]["match"],
        json!([{"header": {"Authorization": ["Bearer {env.REVERB_REGISTRY_TOKEN}"]}}])
    );
    assert_eq!(registry["routes"][1]["handle"][0]["status_code"], 403);
    assert_eq!(
        registry["tls_connection_policies"],
        json!([{"certificate_selection": {"any_tag": ["orbit-websocket-registry"]}}])
    );
    assert_eq!(
        config["apps"]["tls"]["certificates"]["load_files"],
        json!([{"certificate": "/etc/orbit/websocket-registry/registry.crt",
            "key": "/etc/orbit/websocket-registry/registry.key", "tags": ["orbit-websocket-registry"]}])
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
