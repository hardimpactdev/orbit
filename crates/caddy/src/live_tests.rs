use crate::{Applied, Authority, Dial, Listener, client, config, metrics, site};

use super::*;

fn production(id: i64, domain: &str, instance: u64) -> Site {
    Live::site(json!({"id": id, "domain": domain, "publication": "private", "release": instance}))
}

fn custom(id: i64, domain: &str, port: u16) -> Site {
    Live::site(json!({"id": id, "domain": domain, "publication": "private",
        "upstream": format!("http://127.0.0.1:{port}")}))
}

/// A `wake.sock` stand-in: answers every request on Unix socket `path` with 200 and `name`.
async fn unix_backend(path: &Path, name: &'static str) {
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{name}",
                    name.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn the_first_failed_patch_of_multiple_routes_forces_a_load() {
    let live = Live::start().await;
    let (a, b) = (backend("a").await, backend("b").await);
    let sites = |port| vec![custom(1, "a.orbit", port), custom(2, "b.orbit", port)];
    live.caddy.reconcile(sites(a), &[]).await.unwrap();

    // Leave the second route patchable, but change the first route's id behind the agent's back.
    let admin = live.caddy.admin();
    let mut route: Value = admin.get("apps/http/servers/orbit/routes/0").await.unwrap();
    assert_eq!(route["@id"], "route-1");
    route["@id"] = json!("renamed");
    admin.patch_id("route-1", &route).await.unwrap();

    assert_eq!(
        live.caddy.reconcile(sites(b), &[]).await.unwrap(),
        Applied::Loaded
    );
    serves(live.http, "a.orbit", 200, "b").await;
    serves(live.http, "b.orbit", 200, "b").await;
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn failed_admin_changes_leave_the_route_and_saved_state_unchanged() {
    let live = Live::start().await;
    let (a, b) = (backend("a").await, backend("b").await);
    let shop = || production(2, "shop.orbit", 12);
    live.caddy
        .reconcile(vec![dev(1, "a.orbit", a), shop()], &[])
        .await
        .unwrap();
    let base = live.caddy.base();
    let socket = live.caddy.admin().socket();
    let detached = live.path().join("detached.sock");
    std::fs::rename(socket, &detached).unwrap();

    assert!(
        live.caddy
            .switch_release(12, Some(Dial::http(format!("127.0.0.1:{b}"))))
            .await
            .is_err()
    );
    let state_path = live.path().join("agent/caddy.json");
    assert!(!State::read(&state_path).unwrap().releases.contains_key(&12));
    // A failed full reconciliation also leaves the original site serving.
    assert!(
        live.caddy
            .reconcile(
                vec![dev(1, "a.orbit", b), shop(), dev(3, "new.orbit", b)],
                &[]
            )
            .await
            .is_err()
    );
    serves(live.http, "a.orbit", 200, "a").await;

    // A failed sleep from a fresh agent leaves the swap unset.
    let restarted = Caddy::new(socket, base, live.path().join("agent/caddy.json"));
    let wake = live.path().join("wake.sock");
    unix_backend(&wake, "waker").await;
    assert!(
        restarted
            .swap_upstream(1, Some(Dial::unix(wake.to_str().unwrap())), None)
            .await
            .is_err()
    );
    assert!(
        !restarted
            .hold()
            .await
            .unwrap()
            .state()
            .sleeping
            .contains_key(&1)
    );
    serves(live.http, "a.orbit", 200, "a").await;
    std::fs::rename(detached, socket).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_full_load_serves_every_site() {
    let live = Live::start().await;
    let (a, b) = (backend("a").await, backend("b").await);
    let applied = live
        .caddy
        .reconcile(vec![dev(1, "a.orbit", a), dev(2, "b.orbit", b)], &[])
        .await
        .unwrap();
    assert_eq!(applied, Applied::Loaded);
    serves(live.http, "a.orbit", 200, "a").await;
    serves(live.http, "b.orbit", 200, "b").await;
    // The state the load came from is saved for the next agent.
    let saved = State::read(&live.path().join("agent/caddy.json")).unwrap();
    assert_eq!(saved.sites.len(), 2);
    // The same set again changes nothing Caddy serves.
    let again = live
        .caddy
        .reconcile(vec![dev(1, "a.orbit", a), dev(2, "b.orbit", b)], &[])
        .await
        .unwrap();
    assert_eq!(again, Applied::Unchanged);
    // A site the Hub no longer sends goes.
    live.caddy
        .reconcile(vec![dev(1, "a.orbit", a)], &[])
        .await
        .unwrap();
    assert_ne!(answer(live.http, "b.orbit", |_, b| b != "b").await.1, "b");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_new_target_patches_only_its_route() {
    let live = Live::start().await;
    let (a, b, c) = (backend("a").await, backend("b").await, backend("c").await);
    live.caddy
        .reconcile(vec![custom(1, "a.orbit", a), dev(2, "b.orbit", b)], &[])
        .await
        .unwrap();
    // Only route 1's target changed: one PATCH of its route.
    let applied = live
        .caddy
        .reconcile(vec![custom(1, "a.orbit", c), dev(2, "b.orbit", b)], &[])
        .await
        .unwrap();
    assert_eq!(applied, Applied::Patched);
    // A development Instance's new address patches only its route.
    let moved = live
        .caddy
        .reconcile(vec![custom(1, "a.orbit", c), dev(2, "b.orbit", a)], &[])
        .await
        .unwrap();
    assert_eq!(moved, Applied::Patched);
    serves(live.http, "b.orbit", 200, "a").await;
    live.caddy
        .reconcile(vec![custom(1, "a.orbit", c), dev(2, "b.orbit", b)], &[])
        .await
        .unwrap();
    serves(live.http, "a.orbit", 200, "c").await;
    serves(live.http, "b.orbit", 200, "b").await;
    let route: Value = live
        .caddy
        .admin()
        .get("apps/http/servers/orbit/routes/0")
        .await
        .unwrap();
    assert_eq!(route["@id"], "route-1");
    // A new Route is a full load: it adds a TLS name too. Route 2, which another Operation changes, stays as served.
    let added = live
        .caddy
        .reconcile(vec![custom(1, "a.orbit", c), dev(3, "d.orbit", a)], &[2])
        .await
        .unwrap();
    assert_eq!(added, Applied::Loaded);
    serves(live.http, "d.orbit", 200, "a").await;
    serves(live.http, "b.orbit", 200, "b").await;
    let removed = live
        .caddy
        .reconcile(vec![custom(1, "a.orbit", c), dev(2, "b.orbit", b)], &[])
        .await
        .unwrap();
    assert_eq!(removed, Applied::Loaded);
    assert_ne!(answer(live.http, "d.orbit", |_, b| b != "a").await.1, "a");
}

/// Every change makes Caddy start a new admin server and stop the old one in the background; a request the old one
/// accepted but read only after its shutdown began is closed without an answer. Back-to-back changes must each still
/// reach Caddy as the one PATCH they are, and a request right after each one reads the new target.
/// `ORBIT_TEST_CADDY_ROUNDS` sets the number of changes (200) for a longer stress run.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn back_to_back_changes_each_patch_their_route() {
    let live = Live::start().await;
    let (a, b) = (backend("a").await, backend("b").await);
    live.caddy
        .reconcile(vec![custom(1, "a.orbit", a)], &[])
        .await
        .unwrap();
    let rounds: usize = std::env::var("ORBIT_TEST_CADDY_ROUNDS")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(200);
    for round in 0..rounds {
        let to = if round.is_multiple_of(2) { b } else { a };
        let applied = live
            .caddy
            .reconcile(vec![custom(1, "a.orbit", to)], &[])
            .await
            .unwrap();
        assert_eq!(applied, Applied::Patched, "round {round}");
        let want = if round.is_multiple_of(2) { "b" } else { "a" };
        serves(live.http, "a.orbit", 200, want).await;
    }
    let last = if rounds.is_multiple_of(2) { "a" } else { "b" };
    serves(live.http, "a.orbit", 200, last).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn release_switch_and_switch_back_patch_the_published_routes_after_an_agent_restart() {
    let live = Live::start().await;
    let (blue, green) = (backend("blue").await, backend("green").await);
    let unchanged = backend("unrelated").await;
    live.caddy
        .reconcile(
            vec![
                production(5, "shop.orbit", 12),
                production(9, "www.shop.orbit", 12),
                dev(7, "dev.orbit", unchanged),
            ],
            &[],
        )
        .await
        .unwrap();
    let socket = live.caddy.admin().socket();
    let state_path = live.path().join("agent/caddy.json");
    let restarted = Caddy::new(socket, live.caddy.base(), &state_path);

    for (port, name) in [(blue, "blue"), (green, "green"), (blue, "blue")] {
        let dial = Dial::http(format!("127.0.0.1:{port}"));
        assert_eq!(
            restarted
                .switch_release(12, Some(dial.clone()))
                .await
                .unwrap(),
            Applied::Patched
        );
        assert_eq!(restarted.release(12).await.unwrap(), Some(dial.clone()));
        assert_eq!(State::read(&state_path).unwrap().releases[&12], dial);
        for domain in ["shop.orbit", "www.shop.orbit"] {
            serves(live.http, domain, 200, name).await;
        }
        serves(live.http, "dev.orbit", 200, "unrelated").await;
    }
    assert_eq!(
        restarted.switch_release(12, None).await.unwrap(),
        Applied::Patched
    );
    assert_eq!(restarted.release(12).await.unwrap(), None);
    assert_eq!(
        answer(live.http, "shop.orbit", |s, _| s == 503).await.0,
        503
    );
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_release_switch_patches_the_metrics_listener_and_keeps_the_cache_true() {
    let live = Live::start().await;
    live.caddy
        .reconcile(vec![production(5, "shop.orbit", 12)], &[])
        .await
        .unwrap();
    live.caddy
        .set_metrics_listener(Some(crate::MetricsListener {
            scraper: std::net::Ipv4Addr::LOCALHOST,
            port: crate::live_test_support::free_port(),
        }))
        .await
        .unwrap();
    let metrics_paths = async || -> Vec<Value> {
        let routes: Vec<Value> = live
            .caddy
            .admin()
            .get("apps/http/servers/orbit_metrics/routes")
            .await
            .unwrap();
        routes
            .iter()
            .filter_map(|route| route["match"][0]["path"][0].as_str().map(|p| json!(p)))
            .collect()
    };
    assert_eq!(metrics_paths().await, [json!("/metrics")]);

    let dial = Dial::http("127.0.0.2:8080");
    assert_eq!(
        live.caddy.switch_release(12, Some(dial)).await.unwrap(),
        Applied::Patched
    );
    assert_eq!(
        metrics_paths().await,
        [json!("/metrics"), json!("/frankenphp/12")]
    );
    // The cached configuration is what Caddy serves, so a converge of the same sites changes nothing.
    assert_eq!(
        live.caddy
            .reconcile(vec![production(5, "shop.orbit", 12)], &[])
            .await
            .unwrap(),
        Applied::Unchanged
    );

    live.caddy.switch_release(12, None).await.unwrap();
    assert_eq!(metrics_paths().await, [json!("/metrics")]);
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_release_switch_refuses_a_missing_caddy_route_without_changing_other_routes() {
    let live = Live::start().await;
    let (blue, green) = (backend("blue").await, backend("green").await);
    live.caddy
        .reconcile(
            vec![
                production(5, "shop.orbit", 12),
                production(9, "www.shop.orbit", 12),
            ],
            &[],
        )
        .await
        .unwrap();
    let dial = |port| Dial::http(format!("127.0.0.1:{port}"));
    live.caddy
        .switch_release(12, Some(dial(blue)))
        .await
        .unwrap();

    let admin = live.caddy.admin();
    let mut route = admin.route("route-9").await.unwrap();
    route.id = Some("renamed".into());
    admin.patch_id("route-9", &route).await.unwrap();
    assert!(
        live.caddy
            .switch_release(12, Some(dial(green)))
            .await
            .is_err()
    );
    assert!(live.caddy.release(12).await.is_err());
    assert_eq!(
        State::read(&live.path().join("agent/caddy.json"))
            .unwrap()
            .releases[&12],
        dial(blue)
    );
    serves(live.http, "shop.orbit", 200, "blue").await;
    serves(live.http, "www.shop.orbit", 200, "blue").await;
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_failed_state_write_patches_back_every_changed_release_route() {
    let live = Live::start().await;
    let (blue, green) = (backend("blue").await, backend("green").await);
    live.caddy
        .reconcile(
            vec![
                production(5, "shop.orbit", 12),
                production(9, "www.shop.orbit", 12),
            ],
            &[],
        )
        .await
        .unwrap();
    let dial = |port| Dial::http(format!("127.0.0.1:{port}"));
    live.caddy
        .switch_release(12, Some(dial(blue)))
        .await
        .unwrap();

    let state_path = live.path().join("agent/caddy.json");
    std::fs::rename(&state_path, state_path.with_extension("saved")).unwrap();
    std::fs::create_dir(&state_path).unwrap();
    assert!(
        live.caddy
            .switch_release(12, Some(dial(green)))
            .await
            .is_err()
    );
    assert_eq!(live.caddy.release(12).await.unwrap(), Some(dial(blue)));
    for domain in ["shop.orbit", "www.shop.orbit"] {
        serves(live.http, domain, 200, "blue").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_restart_serves_the_saved_sites_and_a_refused_state_leaves_them_serving() {
    let live = Live::start().await;
    let (app, hub) = (backend("app").await, backend("hub").await);
    let protected = Live::site(
        json!({"id": 3, "domain": "protected.orbit", "publication": "private",
        "upstream": format!("http://127.0.0.1:{app}"),
        "authorization": {"hub": format!("127.0.0.1:{hub}"), "path": "/api/v1/example/authorize"}}),
    );
    let open = || custom(4, "open.orbit", app);
    live.caddy
        .reconcile(vec![protected, open()], &[])
        .await
        .unwrap();
    let state_path = live.path().join("agent/caddy.json");
    let restart = || Caddy::new(live.caddy.admin().socket(), live.caddy.base(), &state_path);
    let restarted = restart();
    assert_eq!(restarted.bootstrap(false).await.unwrap(), Applied::Loaded);
    for domain in ["protected.orbit", "open.orbit"] {
        serves(live.http, domain, 200, "app").await;
    }

    let config: Value = live.caddy.admin().get("").await.unwrap();
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    saved["sites"]["3"]["authorization"]
        .as_object_mut()
        .unwrap()
        .remove("hub");
    std::fs::write(&state_path, saved.to_string()).unwrap();
    let refused = restart();
    for answer in [
        refused.bootstrap(false).await,
        refused.reconcile(vec![open()], &[]).await,
    ] {
        let error = answer.unwrap_err();
        assert!(error.starts_with("caddy.state_invalid"), "{error}");
    }
    assert_eq!(
        std::fs::read_to_string(&state_path).unwrap(),
        saved.to_string()
    );
    assert_eq!(live.caddy.admin().get::<Value>("").await.unwrap(), config);
    for domain in ["protected.orbit", "open.orbit"] {
        serves(live.http, domain, 200, "app").await;
    }
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_transferred_release_is_recorded_before_its_routes_and_served_once_they_publish() {
    let live = Live::start().await;
    let release = backend("release").await;
    live.caddy.reconcile(Vec::new(), &[]).await.unwrap();
    let dial = Dial::http(format!("127.0.0.1:{release}"));
    // A switch refuses an Instance without Routes here; a transfer's import records it.
    assert!(
        live.caddy
            .switch_release(12, Some(dial.clone()))
            .await
            .is_err()
    );
    live.caddy.record_release(12, dial.clone()).await.unwrap();
    assert_eq!(live.caddy.release(12).await.unwrap(), Some(dial));
    live.caddy
        .reconcile(vec![production(8, "shop.orbit", 12)], &[])
        .await
        .unwrap();
    serves(live.http, "shop.orbit", 200, "release").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_converge_during_sleep_keeps_the_wake_upstream_and_a_live_release() {
    let live = Live::start().await;
    let (app, release) = (backend("app").await, backend("release").await);
    let wake = live.path().join("wake.sock");
    unix_backend(&wake, "waker").await;
    let sites = || vec![dev(7, "dev.orbit", app), production(8, "shop.orbit", 12)];
    live.caddy.reconcile(sites(), &[]).await.unwrap();
    live.caddy
        .switch_release(12, Some(Dial::http(format!("127.0.0.1:{release}"))))
        .await
        .unwrap();
    // Sleep patches the development site to the local socket.
    let swapped = live
        .caddy
        .swap_upstream(7, Some(Dial::unix(wake.to_str().unwrap())), None)
        .await
        .unwrap();
    assert_eq!(swapped, Applied::Patched);
    serves(live.http, "dev.orbit", 200, "waker").await;
    // The Hub converges the node while the Instance sleeps; neither the swap nor the release goes back.
    assert_eq!(
        live.caddy.reconcile(sites(), &[]).await.unwrap(),
        Applied::Unchanged
    );
    serves(live.http, "dev.orbit", 200, "waker").await;
    serves(live.http, "shop.orbit", 200, "release").await;
    // A new agent reads the same state and keeps them too, also through a full load.
    let next = Caddy::new(
        live.caddy.admin().socket(),
        live.caddy.base(),
        live.path().join("agent/caddy.json"),
    );
    assert_eq!(next.reconcile(sites(), &[]).await.unwrap(), Applied::Loaded);
    serves(live.http, "dev.orbit", 200, "waker").await;
    serves(live.http, "shop.orbit", 200, "release").await;
    assert!(next.hold().await.unwrap().state().sleeping.contains_key(&7));
    assert_eq!(
        next.swap_upstream(7, None, None).await.unwrap(),
        Applied::Patched
    );
    serves(live.http, "dev.orbit", 200, "app").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn caddy_counts_each_hosts_requests_and_a_restart_is_a_new_baseline() {
    let mut live = Live::start().await;
    let (a, b) = (backend("a").await, backend("b").await);
    live.caddy
        .reconcile(vec![dev(1, "a.orbit", a), dev(2, "b.orbit", b)], &[])
        .await
        .unwrap();
    let counts = |text: &str| metrics::requests_per_host(text);
    let before = counts(&live.caddy.admin().metrics().await.unwrap());
    for _ in 0..3 {
        assert_eq!(answer(live.http, "a.orbit", |s, _| s == 200).await.0, 200);
    }
    assert_eq!(answer(live.http, "b.orbit", |s, _| s == 200).await.0, 200);
    let after = counts(&live.caddy.admin().metrics().await.unwrap());
    let grew =
        |host: &str| after.get(host).copied().unwrap_or(0) - before.get(host).copied().unwrap_or(0);
    // Every request passes the site's route and its proxy: Caddy counts each handler, at least once per request.
    assert!(grew("a.orbit") >= 3, "{after:?}");
    assert!(grew("b.orbit") >= 1, "{after:?}");
    assert!(grew("a.orbit") > grew("b.orbit"), "{after:?}");

    let mut watch = metrics::Activity::default();
    watch.sample(&after, 1_000);
    assert_eq!(answer(live.http, "b.orbit", |s, _| s == 200).await.0, 200);
    watch.sample(&counts(&live.caddy.admin().metrics().await.unwrap()), 2_000);
    assert_eq!(watch.last_visit(["b.orbit"]), Some(2_000));
    assert_eq!(watch.last_visit(["a.orbit"]), Some(1_000));
    // Caddy restarts: its counters start again from zero. A new baseline, not a visit.
    live.stop().await;
    live.run().await;
    let restarted = counts(&live.caddy.admin().metrics().await.unwrap());
    assert!(
        restarted.get("a.orbit").copied().unwrap_or(0) < after["a.orbit"],
        "{restarted:?}"
    );
    watch.sample(&restarted, 3_000);
    assert_eq!(watch.last_visit(["a.orbit"]), Some(1_000));
    assert_eq!(answer(live.http, "a.orbit", |s, _| s == 200).await.0, 200);
    watch.sample(&counts(&live.caddy.admin().metrics().await.unwrap()), 4_000);
    assert_eq!(watch.last_visit(["a.orbit"]), Some(4_000));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_restarted_caddy_resumes_its_routes() {
    let mut live = Live::start().await;
    let a = backend("a").await;
    live.caddy
        .reconcile(vec![dev(1, "a.orbit", a)], &[])
        .await
        .unwrap();
    live.stop().await;
    live.run().await;
    serves(live.http, "a.orbit", 200, "a").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn public_site_uses_the_acme_store_and_patches_only_its_route_after_agent_restart() {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};

    let domain = "shop.example.test";
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let root_key = KeyPair::generate().unwrap();
    let root = params.self_signed(&root_key).unwrap();
    let issuer = Issuer::new(params, root_key);
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec![domain.into()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    let metadata = json!({"sans": [domain], "issuer_data": {
        "ca": "https://acme-v02.api.letsencrypt.org/directory"
    }});
    let live = Live::start_with_storage(|storage| {
        // Seed all three files before Caddy's first storage cleanup starts.
        let store = storage
            .join("certificates/acme-v02.api.letsencrypt.org-directory")
            .join(domain);
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(format!("{domain}.crt")), cert.pem()).unwrap();
        std::fs::write(store.join(format!("{domain}.key")), key.serialize_pem()).unwrap();
        std::fs::write(store.join(format!("{domain}.json")), metadata.to_string()).unwrap();
    })
    .await;
    let base = live.caddy.base();

    let first = backend("first").await;
    let second = backend("second").await;
    let other = backend("other").await;
    let mut site = custom(17, domain, first);
    site.publication = site::Publication::Public;
    let check = uuid::Uuid::new_v4();
    live.caddy
        .reconcile(vec![custom(18, "other.orbit", other)], &[])
        .await
        .unwrap();
    live.caddy
        .change_sites(vec![site], &[], Some(check))
        .await
        .unwrap();
    let untouched = live.caddy.admin().route("route-18").await.unwrap();

    #[expect(deprecated, reason = "Use the same provider as the agent")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let certificate = reqwest::Certificate::from_pem(root.pem().as_bytes()).unwrap();
    #[expect(clippy::disallowed_methods, reason = "loopback test HTTP client")]
    let client = reqwest::Client::builder()
        .no_proxy()
        .tls_certs_only([certificate])
        .resolve(domain, ([127, 0, 0, 1], base.https_port).into())
        .timeout(SETTLE)
        .build()
        .unwrap();
    let url = format!("https://{domain}:{}", base.https_port);
    let path = build::ingress_check_path(check);
    let probe = client
        .get(format!("{url}{path}/fresh-probe"))
        .send()
        .await
        .unwrap();
    assert_eq!(probe.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(
        probe.headers()[build::INGRESS_CHECK_HEADER],
        check.to_string().as_str()
    );
    let get = || client.get(&url).send();
    assert_eq!(get().await.unwrap().text().await.unwrap(), "first");

    // Drop the agent's in-memory cache while leaving Caddy and its autosave running.
    let caddy = Caddy::new(
        base.admin_socket.clone(),
        base,
        live.path().join("agent/caddy.json"),
    );
    assert_eq!(
        caddy
            .switch_proxy(17, format!("http://127.0.0.1:{second}"))
            .await
            .unwrap(),
        Applied::Patched
    );
    let after = async {
        loop {
            if let Ok(reply) = get().await
                && reply.text().await.is_ok_and(|body| body == "second")
            {
                return;
            }
        }
    };
    tokio::time::timeout(SETTLE, after).await.unwrap();
    assert_eq!(caddy.admin().route("route-18").await.unwrap(), untouched);
    serves(live.http, "other.orbit", 200, "other").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn private_sites_and_the_websocket_servers_serve_over_tls() {
    let live = Live::start().await;
    let curl = which("curl").expect("TLS tests require curl");
    let a = backend("a").await;
    let reverb = backend("reverb").await;
    let base = live.caddy.base();
    live.caddy
        .reconcile(vec![dev(1, "a.orbit", a)], &[])
        .await
        .unwrap();
    let listener_port = free_port();
    live.caddy
        .set_listener(Some(Listener {
            hostname: "reverb.orbit".into(),
            binds: vec!["127.0.0.1".parse().unwrap()],
            port: listener_port,
            upstream: reverb,
        }))
        .await
        .unwrap();
    live.certificate("a.orbit").await;
    live.certificate("reverb.orbit").await;
    let root = live
        .caddy
        .admin()
        .authority(build::AUTHORITY)
        .await
        .unwrap()
        .root_certificate;
    assert!(root.starts_with("-----BEGIN CERTIFICATE-----"), "{root}");
    let ca = live.path().join("root.crt");
    std::fs::write(&ca, &root).unwrap();
    let curl = |args: &[&str]| {
        let out = std::process::Command::new(&curl)
            .args(["-s", "-w", " %{http_code}"])
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let ca = ca.display().to_string();
    let https = base.https_port;
    assert_eq!(
        curl(&[
            "--cacert",
            &ca,
            "--resolve",
            &format!("a.orbit:{https}:127.0.0.1"),
            &format!("https://a.orbit:{https}/")
        ]),
        "a 200"
    );
    assert_eq!(
        curl(&[
            "--cacert",
            &ca,
            "--resolve",
            &format!("reverb.orbit:{listener_port}:127.0.0.1"),
            &format!("https://reverb.orbit:{listener_port}/app")
        ]),
        "reverb 200"
    );
    assert_eq!(
        curl(&[
            "--cacert",
            &ca,
            "--resolve",
            &format!("reverb.orbit:{listener_port}:127.0.0.1"),
            &format!("https://reverb.orbit:{listener_port}/internal/orbit/registry-changed")
        ]),
        " 403"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_loaded_authority_signs_private_sites() {
    let live = Live::start().await;
    let curl = which("curl").expect("TLS tests require curl");
    let openssl = which("openssl").expect("authority tests require openssl");
    let dir = live.path();
    let run = |args: &[&str]| {
        let out = std::process::Command::new(&openssl)
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "openssl {args:?}: {out:?}");
    };
    run(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:P-256",
        "-nodes",
        "-days",
        "2",
        "-subj",
        "/CN=Fleet Root",
        "-addext",
        "basicConstraints=critical,CA:true",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
        "-keyout",
        "root.key",
        "-out",
        "root.crt",
    ]);
    run(&[
        "req",
        "-new",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:P-256",
        "-nodes",
        "-subj",
        "/CN=Node Intermediate",
        "-keyout",
        "intermediate.key",
        "-out",
        "intermediate.csr",
    ]);
    std::fs::write(
        dir.join("ca.ext"),
        "basicConstraints=critical,CA:true,pathlen:0\nkeyUsage=critical,keyCertSign,cRLSign\n",
    )
    .unwrap();
    run(&[
        "x509",
        "-req",
        "-in",
        "intermediate.csr",
        "-CA",
        "root.crt",
        "-CAkey",
        "root.key",
        "-CAcreateserial",
        "-days",
        "1",
        "-extfile",
        "ca.ext",
        "-out",
        "intermediate.crt",
    ]);
    let file = |name: &str| dir.join(name).display().to_string();
    let mut base = live.caddy.base();
    base.authority = Some(Authority {
        root: config::KeyPair {
            certificate: file("root.crt"),
            private_key: None,
            format: "pem_file".into(),
        },
        intermediate: Some(config::KeyPair {
            certificate: file("intermediate.crt"),
            private_key: Some(file("intermediate.key")),
            format: "pem_file".into(),
        }),
    });
    live.caddy.set_base(base);
    // The node's intermediate takes effect with a load that reads its files again.
    let applied = live.caddy.bootstrap(true).await.unwrap();
    assert_eq!(applied, Applied::Loaded);
    let a = backend("a").await;
    live.caddy
        .reconcile(vec![dev(1, "a.orbit", a)], &[])
        .await
        .unwrap();
    live.certificate("a.orbit").await;
    let https = live.caddy.base().https_port;
    let out = std::process::Command::new(curl)
        .args([
            "-s",
            "-w",
            " %{http_code}",
            "--cacert",
            &file("root.crt"),
            "--resolve",
        ])
        .arg(format!("a.orbit:{https}:127.0.0.1"))
        .arg(format!("https://a.orbit:{https}/"))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "a 200");

    // A rotation writes a new intermediate at the same paths; a load that reads the files again takes it.
    let before = live
        .caddy
        .admin()
        .authority(build::AUTHORITY)
        .await
        .unwrap();
    assert_eq!(
        before.intermediate_certificate.trim(),
        std::fs::read_to_string(dir.join("intermediate.crt"))
            .unwrap()
            .trim()
    );
    run(&[
        "req",
        "-new",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:P-256",
        "-nodes",
        "-subj",
        "/CN=Node Intermediate 2",
        "-keyout",
        "intermediate.key",
        "-out",
        "intermediate.csr",
    ]);
    run(&[
        "x509",
        "-req",
        "-in",
        "intermediate.csr",
        "-CA",
        "root.crt",
        "-CAkey",
        "root.key",
        "-CAcreateserial",
        "-days",
        "1",
        "-extfile",
        "ca.ext",
        "-out",
        "intermediate.crt",
    ]);
    assert_eq!(live.caddy.bootstrap(false).await.unwrap(), Applied::Loaded);
    let unchanged = live
        .caddy
        .admin()
        .authority(build::AUTHORITY)
        .await
        .unwrap();
    assert_eq!(
        unchanged.intermediate_certificate,
        before.intermediate_certificate
    );
    live.caddy.bootstrap(true).await.unwrap();
    let after = live
        .caddy
        .admin()
        .authority(build::AUTHORITY)
        .await
        .unwrap();
    assert_eq!(
        after.intermediate_certificate.trim(),
        std::fs::read_to_string(dir.join("intermediate.crt"))
            .unwrap()
            .trim()
    );
    assert_ne!(
        after.intermediate_certificate,
        before.intermediate_certificate
    );
}

fn which(name: &str) -> Result<PathBuf, ()> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .ok_or(())
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn relocation_replay_preserves_other_sites_and_drops_the_old_listener() {
    let live = Live::start().await;
    let port = backend("still serving").await;
    let staying = custom(1, "stays.orbit", port);
    let moving = custom(2, "moves.orbit", port);
    live.caddy
        .reconcile(vec![staying.clone(), moving], &[])
        .await
        .unwrap();
    live.caddy
        .set_listener(Some(Listener {
            hostname: "reverb.orbit".into(),
            binds: vec![std::net::Ipv4Addr::LOCALHOST],
            port: free_port(),
            upstream: port,
        }))
        .await
        .unwrap();

    live.caddy.change_sites(vec![], &[2], None).await.unwrap();
    // A fresh cache reads persisted state, just as a restarted agent does.
    let resumed = Caddy::new(
        live.caddy.admin().socket(),
        live.caddy.base(),
        live.path().join("agent/caddy.json"),
    );
    resumed.change_sites(vec![], &[2], None).await.unwrap();
    resumed.set_listener(None).await.unwrap();

    let sites = resumed.hold().await.unwrap().state().sites.clone();
    assert_eq!(sites, std::collections::BTreeMap::from([(1, staying)]));
    let servers: Value = resumed.admin().get("apps/http/servers").await.unwrap();
    assert!(servers.get(build::WEBSOCKET).is_none());
    serves(live.http, "stays.orbit", 200, "still serving").await;
}

#[tokio::test]
async fn listener_withdrawal_cannot_succeed_without_the_admin_socket() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("admin.sock");
    let path = dir.path().join("state.json");
    let caddy = Caddy::new(
        &socket,
        Base {
            admin_socket: socket.display().to_string(),
            storage: dir.path().join("storage").display().to_string(),
            http_port: 80,
            https_port: 443,
            varnish_port: orbit_proto::role_settings::DEFAULT_VARNISH_PORT,
            varnish_origin_port: orbit_proto::role_settings::DEFAULT_VARNISH_ORIGIN_PORT,
            authority: None,
            root_sha256: None,
        },
        &path,
    );
    let mut before = State::default();
    before.websocket.listener = Some(Listener {
        hostname: "reverb.orbit".into(),
        binds: vec![std::net::Ipv4Addr::LOCALHOST],
        port: 8443,
        upstream: 8790,
    });
    before.write(&path).unwrap();

    assert!(caddy.set_listener(None).await.is_err());
    assert_eq!(State::read(&path).unwrap(), before);
}

/// Gives a live Caddy its own intermediate under the imported fleet root, which joining a Cluster needs.
async fn install_fleet_pki(live: &Live) {
    install_fleet_pki_for(live, &[]).await;
}

/// [`install_fleet_pki`] with an intermediate that permits only `names` and what is below them, when there are any.
async fn install_fleet_pki_for(live: &Live, names: &[&str]) {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose};

    let root = include_str!("../../hub-core/src/pki_fixtures/throwaway-root.crt");
    let key = include_str!("../../hub-core/src/pki_fixtures/throwaway-root.pkcs8.key");
    let issuer = Issuer::from_ca_cert_pem(root, KeyPair::from_pem(key).unwrap()).unwrap();
    let pair = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let permitted = names
        .iter()
        .map(|name| rcgen::GeneralSubtree::DnsName((*name).into()));
    ca.name_constraints = (!names.is_empty()).then(|| rcgen::NameConstraints {
        permitted_subtrees: permitted.collect(),
        excluded_subtrees: Vec::new(),
    });
    let certificate = ca.signed_by(&pair, &issuer).unwrap().pem();
    let write = |name, content: &str| {
        let path = live.dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path.display().to_string()
    };
    let mut base = live.caddy.base();
    base.root_sha256 = Some(orbit_proto::pki::sha256_hex(root.as_bytes()));
    base.authority = Some(Authority {
        root: config::KeyPair {
            certificate: write("fleet-root.crt", root),
            private_key: None,
            format: "pem_file".into(),
        },
        intermediate: Some(config::KeyPair {
            certificate: write("intermediate.crt", &certificate),
            private_key: Some(write("intermediate.key", &pair.serialize_pem())),
            format: "pem_file".into(),
        }),
    });
    live.caddy.set_base(base);
    live.caddy.bootstrap(true).await.unwrap();
}

/// Configure two managed Caddies with distinct intermediates under the imported RSA root. The Router proxies only the
/// member names it is given and obtains no certificate for any other name.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn cluster_router_proxies_only_its_member_names_under_the_imported_root() {
    use orbit_proto::cluster::{Config, Configure, Proxy};

    let router = Live::start().await;
    let old = Live::start().await;
    for live in [&router, &old] {
        install_fleet_pki(live).await;
    }
    let backend = backend("member").await;
    old.caddy
        .reconcile(vec![dev(1, "shop.prod", backend)], &[])
        .await
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        old.certificate("shop.prod"),
    )
    .await
    .unwrap();
    let input = Configure {
        cluster_id: 1,
        config: Some(Config {
            member_sources: vec![],
            router_sources: vec!["10.44.0.0/24".into()],
            proxies: vec![
                Proxy {
                    domain: "shop.prod".into(),
                    upstream: format!("127.0.0.1:{}", old.caddy.base().https_port),
                    route: None,
                    certificate: None,
                },
                Proxy {
                    domain: "local.orbit".into(),
                    upstream: format!("127.0.0.1:{}", old.caddy.base().https_port),
                    route: None,
                    certificate: None,
                },
            ],
            direct_clients: vec![],
        }),
    };
    router.caddy.configure_cluster(input).await.unwrap();
    // Transfer onto the Router installs a local site before withdrawing its member proxy.
    router
        .caddy
        .reconcile(vec![dev(3, "local.orbit", backend)], &[])
        .await
        .unwrap();
    // Caddy obtains the certificates of the names it serves just after the load, never during a handshake.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        router.certificate("shop.prod").await;
        router.certificate("local.orbit").await;
    })
    .await
    .unwrap();
    let port = router.caddy.base().https_port;
    let request = |host: &str| {
        let mut curl = Command::new("curl");
        curl.args([
            "--fail",
            "--silent",
            "--show-error",
            "--noproxy",
            "*",
            "--max-time",
            "10",
            "--cacert",
        ])
        .arg(router.dir.path().join("fleet-root.crt"))
        .args([
            "--resolve",
            &format!("{host}:{port}:127.0.0.1"),
            &format!("https://{host}:{port}/"),
        ]);
        curl
    };
    for host in ["shop.prod", "local.orbit"] {
        let answer = request(host).output().await.unwrap();
        assert!(
            answer.status.success(),
            "{host}: {}",
            String::from_utf8_lossy(&answer.stderr)
        );
        assert_eq!(answer.stdout, b"member");
    }
    // No certificate on demand: a name the Router does not serve fails the TLS handshake.
    for host in ["anything.old.test", "other.prod"] {
        let outside = request(host).output().await.unwrap();
        assert_eq!(outside.status.code(), Some(35), "{host}: {outside:?}");
    }

    router
        .caddy
        .configure_cluster(Configure {
            cluster_id: 1,
            config: None,
        })
        .await
        .unwrap();
    assert!(
        router
            .caddy
            .hold()
            .await
            .unwrap()
            .state()
            .clusters
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn analytics_tracking_route_serves_only_its_paths_and_is_withdrawn() {
    let live = Live::start().await;
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose};

    let root = include_str!("../../hub-core/src/pki_fixtures/throwaway-root.crt");
    let key = include_str!("../../hub-core/src/pki_fixtures/throwaway-root.pkcs8.key");
    let issuer = Issuer::from_ca_cert_pem(root, KeyPair::from_pem(key).unwrap()).unwrap();
    let pair = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    let certificate = ca.signed_by(&pair, &issuer).unwrap().pem();
    let write = |name, content: &str| {
        let path = live.path().join(name);
        std::fs::write(&path, content).unwrap();
        path.display().to_string()
    };
    let mut base = live.caddy.base();
    base.root_sha256 = Some(orbit_proto::pki::sha256_hex(root.as_bytes()));
    base.authority = Some(Authority {
        root: config::KeyPair {
            certificate: write("fleet-root.crt", root),
            private_key: None,
            format: "pem_file".into(),
        },
        intermediate: Some(config::KeyPair {
            certificate: write("intermediate.crt", &certificate),
            private_key: Some(write("intermediate.key", &pair.serialize_pem())),
            format: "pem_file".into(),
        }),
    });
    let https = base.https_port;
    live.caddy.set_base(base);
    let plausible = custom(1, "analytics.orbit", backend("plausible").await);
    let tracker = serde_json::from_value(json!({
        "id": 2, "domain": "analytics.shop.orbit", "publication": "private",
        "upstream": format!("https://127.0.0.1:{https}"),
        "restricted_proxy": {"tls_server_name": "analytics.orbit", "paths": ["/js/*", "/api/event"]},
    })).unwrap();
    live.caddy
        .reconcile(vec![plausible.clone(), tracker], &[])
        .await
        .unwrap();
    let installed = live.caddy.admin().route("route-2").await.unwrap();
    assert_eq!(installed.matches[0].host, ["analytics.shop.orbit"]);
    tokio::time::timeout(SETTLE, live.certificate("analytics.orbit"))
        .await
        .unwrap();
    #[expect(deprecated, reason = "Use the same provider as the agent")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    #[expect(clippy::disallowed_methods, reason = "loopback test HTTP client")]
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let request = |method, path| {
        http.request(method, format!("http://127.0.0.1:{}{path}", live.http))
            .header("Host", "analytics.shop.orbit")
    };
    let script = request(reqwest::Method::GET, "/js/script.js")
        .send()
        .await
        .unwrap();
    assert_eq!(
        script.status(),
        reqwest::StatusCode::OK,
        "{:?}",
        live.log.0.lock().unwrap()
    );
    assert_eq!(script.text().await.unwrap(), "plausible");
    let event = request(reqwest::Method::POST, "/api/event")
        .send()
        .await
        .unwrap();
    assert_eq!(event.status(), reqwest::StatusCode::OK);
    let management = request(reqwest::Method::GET, "/api/v1/sites")
        .send()
        .await
        .unwrap();
    assert_eq!(management.status(), reqwest::StatusCode::NOT_FOUND);
    live.caddy.reconcile(vec![plausible], &[]).await.unwrap();
    assert!(matches!(
        live.caddy.admin().route("route-2").await,
        Err(client::AdminError::Refused {
            status: reqwest::StatusCode::NOT_FOUND,
            ..
        })
    ));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn public_production_proxy_preserves_public_forwarded_host_through_member() {
    let router = Live::start().await;
    let member = Live::start().await;
    use orbit_proto::cluster::{Config, Configure, Proxy};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let root = include_str!("../../hub-core/src/pki_fixtures/throwaway-root.crt");
    let key = include_str!("../../hub-core/src/pki_fixtures/throwaway-root.pkcs8.key");
    let issuer = Issuer::from_ca_cert_pem(root, KeyPair::from_pem(key).unwrap()).unwrap();
    for live in [&router, &member] {
        let pair = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::default();
        ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let certificate = ca.signed_by(&pair, &issuer).unwrap().pem();
        let write = |name, content: &str| {
            let path = live.path().join(name);
            std::fs::write(&path, content).unwrap();
            path.display().to_string()
        };
        let mut base = live.caddy.base();
        base.root_sha256 = Some(orbit_proto::pki::sha256_hex(root.as_bytes()));
        base.authority = Some(Authority {
            root: config::KeyPair {
                certificate: write("fleet-root.crt", root),
                private_key: None,
                format: "pem_file".into(),
            },
            intermediate: Some(config::KeyPair {
                certificate: write("intermediate.crt", &certificate),
                private_key: Some(write("intermediate.key", &pair.serialize_pem())),
                format: "pem_file".into(),
            }),
        });
        live.caddy.set_base(base);
        live.caddy.bootstrap(true).await.unwrap();
    }

    // Echo Host and X-Forwarded-Host received by the backend application.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&buf[..n]);
                let mut host = String::new();
                let mut xfh = String::new();
                for line in text.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("host") {
                            host = v.trim().to_owned();
                        } else if k.eq_ignore_ascii_case("x-forwarded-host") {
                            xfh = v.trim().to_owned();
                        }
                    }
                }
                let body = format!("host={host};xfh={xfh}");
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });

    member
        .caddy
        .configure_cluster(Configure {
            cluster_id: 2,
            config: Some(Config {
                member_sources: vec!["127.0.0.1".into()],
                router_sources: vec![],
                proxies: vec![],
                direct_clients: vec![],
            }),
        })
        .await
        .unwrap();
    member
        .caddy
        .reconcile(vec![custom(55, "shop-alt.prod", app_port)], &[])
        .await
        .unwrap();

    router
        .caddy
        .configure_cluster(Configure {
            cluster_id: 2,
            config: Some(Config {
                member_sources: vec![],
                router_sources: vec!["127.0.0.1".into()],
                proxies: vec![Proxy {
                    domain: "shop-alt.prod".into(),
                    upstream: format!("127.0.0.1:{}", member.caddy.base().https_port),
                    route: None,
                    certificate: None,
                }],
                direct_clients: vec![],
            }),
        })
        .await
        .unwrap();
    let public_site: Site = serde_json::from_value(json!({
        "id": 42, "domain": "shop.example.orbit", "publication": "private",
        "upstream": "https://shop-alt.prod",
    }))
    .unwrap();
    router
        .caddy
        .reconcile(vec![public_site], &[])
        .await
        .unwrap();
    // Caddy obtains the certificates of the names it serves just after the load, never during a handshake.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        member.certificate("shop-alt.prod").await;
        router.certificate("shop.example.orbit").await;
    })
    .await
    .unwrap();

    let port = router.caddy.base().https_port;
    let answer = Command::new("curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--noproxy",
            "*",
            "--max-time",
            "10",
            "--cacert",
        ])
        .arg(router.dir.path().join("fleet-root.crt"))
        .args([
            "--resolve",
            &format!("shop.example.orbit:{port}:127.0.0.1"),
            &format!("https://shop.example.orbit:{port}/"),
        ])
        .output()
        .await
        .unwrap();
    assert!(
        answer.status.success(),
        "{}",
        String::from_utf8_lossy(&answer.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&answer.stdout),
        format!("host=shop-alt.prod;xfh=shop.example.orbit:{port}")
    );

    // A direct private visit through the Cluster Router still sees the private hostname.
    let preview = Command::new("curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--noproxy",
            "*",
            "--max-time",
            "10",
            "--cacert",
        ])
        .arg(router.dir.path().join("fleet-root.crt"))
        .args([
            "--resolve",
            &format!("shop-alt.prod:{port}:127.0.0.1"),
            &format!("https://shop-alt.prod:{port}/"),
        ])
        .output()
        .await
        .unwrap();
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&preview.stdout),
        format!("host=shop-alt.prod;xfh=shop-alt.prod:{port}")
    );
}

/// The fleet Mailpit's boundary: a visitor from outside the site's network gets no answer, connecting directly to the
/// HTTPS port or through a front web server on this host, whatever it claims in `X-Forwarded-For`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_site_for_one_network_answers_no_other_visitor() {
    let live = Live::start().await;
    install_fleet_pki(&live).await;
    let inbox = backend("inbox").await;
    let site = |network: &str| {
        Live::site(
            json!({"id": 1, "domain": "mailpit.orbit", "publication": "private",
            "upstream": format!("http://127.0.0.1:{inbox}"), "clients": [network]}),
        )
    };
    live.caddy
        .reconcile(vec![site("10.44.0.0/24")], &[])
        .await
        .unwrap();
    let https = live.caddy.base().https_port;
    // This host's own address on its network: a direct client that is neither loopback nor in 10.44.0.0/24.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("192.0.2.1:9").unwrap();
    let outside = socket.local_addr().unwrap().ip();
    assert!(!outside.is_loopback());
    let get = |url: String, address: String, forwarded: Option<&str>| {
        let mut curl = std::process::Command::new("curl");
        curl.args(["-sk", "--noproxy", "*", "-m", "5", "--resolve", &address]);
        if let Some(chain) = forwarded {
            curl.args(["-H", &format!("X-Forwarded-For: {chain}")]);
        }
        let out = curl.arg(url).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let direct = |forwarded| {
        get(
            format!("https://mailpit.orbit:{https}/"),
            format!("mailpit.orbit:{https}:{outside}"),
            forwarded,
        )
    };
    let front = |forwarded| {
        get(
            format!("http://mailpit.orbit:{}/", live.http),
            format!("mailpit.orbit:{}:127.0.0.1", live.http),
            forwarded,
        )
    };
    assert_eq!(front(Some("10.44.0.5")), "inbox");
    for refused in [None, Some("192.0.2.9"), Some("10.44.0.5, 192.0.2.9")] {
        assert_eq!(front(refused), "", "front: {refused:?}");
    }
    for refused in [None, Some("10.44.0.5")] {
        assert_eq!(direct(refused), "", "direct: {refused:?}");
    }
    // The same direct connection is answered once its own address is in the network.
    live.caddy
        .reconcile(vec![site(&format!("{outside}/32"))], &[])
        .await
        .unwrap();
    assert_eq!(direct(None), "inbox");
    // A Cluster rule takes direct visitors' place, whatever the site's networks say.
    live.caddy
        .configure_cluster(orbit_proto::cluster::Configure {
            cluster_id: 1,
            config: Some(orbit_proto::cluster::Config {
                member_sources: vec!["192.0.2.9".into()],
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    assert_eq!(direct(None), "", "a direct visitor behind a Router");
}

/// The fleet Mailpit through two real Caddies: a Router that still admits a member's earlier LAN address, and the
/// holder it reaches over the LAN. Loopback addresses stand in for the visitors, which the Router tells apart.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_router_brings_a_site_only_visitors_from_its_own_networks() {
    use orbit_proto::cluster::{Config, Configure, DirectClients, Proxy};

    const WIREGUARD: &str = "127.0.9.5";
    const OBSOLETE_LAN: &str = "127.0.6.40";
    let (router, holder) = tokio::join!(Live::start(), Live::start());
    install_fleet_pki(&router).await;
    install_fleet_pki(&holder).await;
    let (inbox, shop) = (backend("inbox").await, backend("shop").await);
    holder
        .caddy
        .reconcile(
            vec![
                Live::site(
                    json!({"id": 1, "domain": "mailpit.orbit", "publication": "private",
                    "upstream": format!("http://127.0.0.1:{inbox}"), "clients": ["127.0.9.0/24"]}),
                ),
                dev(2, "shop.orbit", shop),
            ],
            &[],
        )
        .await
        .unwrap();
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("192.0.2.1:9").unwrap();
    let lan = socket.local_addr().unwrap().ip();
    let proxy = |domain: &str| Proxy {
        domain: domain.into(),
        upstream: format!("{lan}:{}", holder.caddy.base().https_port),
        route: None,
        certificate: None,
    };
    router
        .caddy
        .configure_cluster(Configure {
            cluster_id: 1,
            config: Some(Config {
                router_sources: vec!["127.0.9.0/24".into(), OBSOLETE_LAN.into()],
                proxies: vec![proxy("mailpit.orbit"), proxy("shop.orbit")],
                ..Config::default()
            }),
        })
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        holder.certificate("mailpit.orbit").await;
        holder.certificate("shop.orbit").await;
        router.certificate("mailpit.orbit").await;
        router.certificate("shop.orbit").await;
    })
    .await
    .unwrap();
    let port = router.caddy.base().https_port;
    let visit = async |visitor: &str, host: &str| {
        let out = Command::new("curl")
            .args(["-sk", "--noproxy", "*", "-m", "5", "--interface", visitor])
            .args(["--resolve", &format!("{host}:{port}:127.0.0.1")])
            .arg(format!("https://{host}:{port}/"))
            .output()
            .await
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let rule = |direct_clients: Vec<DirectClients>| Configure {
        cluster_id: 1,
        config: Some(Config {
            member_sources: vec![lan.to_string()],
            direct_clients,
            ..Config::default()
        }),
    };
    let policy = |domain: &str, clients: &[&str]| DirectClients {
        domain: domain.into(),
        clients: clients.iter().map(|&c| c.into()).collect(),
    };
    // Without a rule for the Router the holder cannot tell its visitors: it answers none of them.
    assert_eq!(visit(WIREGUARD, "mailpit.orbit").await, "");
    // The transition, then the rule that stays.
    let both = vec![
        policy("mailpit.orbit", &["127.0.9.0/24"]),
        policy("shop.orbit", &["0.0.0.0/0", "::/0"]),
    ];
    for direct in [both, vec![]] {
        holder.caddy.configure_cluster(rule(direct)).await.unwrap();
        assert_eq!(visit(WIREGUARD, "mailpit.orbit").await, "inbox");
        assert_eq!(visit(OBSOLETE_LAN, "mailpit.orbit").await, "");
        for visitor in [WIREGUARD, OBSOLETE_LAN] {
            assert_eq!(visit(visitor, "shop.orbit").await, "shop", "{visitor}");
        }
    }
    // The holder leaves the Cluster. While it keeps the rule for both paths, a private site published since has no entry
    // there and refuses direct visitors; once it drops the rule, that site answers them and the Router is a stranger.
    let https = holder.caddy.base().https_port;
    let fresh = Live::site(
        json!({"id": 3, "domain": "fresh.orbit", "publication": "private",
        "upstream": format!("http://127.0.0.1:{shop}")}),
    );
    let inbox = Live::site(
        json!({"id": 1, "domain": "mailpit.orbit", "publication": "private",
        "upstream": format!("http://127.0.0.1:{inbox}"), "clients": ["127.0.9.0/24"]}),
    );
    let both = vec![policy("mailpit.orbit", &["127.0.9.0/24"])];
    let mut stale = rule(both);
    stale.config.as_mut().unwrap().member_sources = vec!["192.0.2.16".into()];
    holder.caddy.configure_cluster(stale).await.unwrap();
    holder
        .caddy
        .reconcile(vec![inbox, fresh], &[])
        .await
        .unwrap();
    let direct = async || {
        let out = Command::new("curl")
            .args(["-sk", "--noproxy", "*", "-m", "5"])
            .args(["--resolve", &format!("fresh.orbit:{https}:{lan}")])
            .arg(format!("https://fresh.orbit:{https}/"))
            .output()
            .await
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(direct().await, "", "the rule of the former Cluster");
    let cleared = Configure {
        cluster_id: 1,
        config: None,
    };
    holder.caddy.configure_cluster(cleared).await.unwrap();
    assert_eq!(direct().await, "shop");
    assert_eq!(
        visit(WIREGUARD, "mailpit.orbit").await,
        "",
        "the former Router"
    );
}

/// A public authority stand-in.
struct PublicAuthority {
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    root: String,
}

impl PublicAuthority {
    fn new() -> Self {
        let mut params = rcgen::CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let name = (rcgen::DnType::CommonName, "Public Authority");
        params.distinguished_name.push(name.0, name.1);
        let key = rcgen::KeyPair::generate().unwrap();
        let root = params.self_signed(&key).unwrap().pem();
        let issuer = rcgen::Issuer::new(params, key);
        Self { issuer, root }
    }

    /// A certificate for `domain` as the Hub sends it, and the SHA-256 of its leaf.
    fn issue(&self, domain: &str) -> (orbit_proto::pki::PublicCertificate, String) {
        let key = rcgen::KeyPair::generate().unwrap();
        let leaf = rcgen::CertificateParams::new(vec![domain.into()])
            .unwrap()
            .signed_by(&key, &self.issuer)
            .unwrap();
        let certificate = orbit_proto::pki::PublicCertificate {
            chain: leaf.pem(),
            key: key.serialize_pem().into(),
        };
        (certificate, orbit_proto::pki::sha256_hex(leaf.der()))
    }
}

/// The SHA-256 of the leaf that `domain` presents on `port` and the body of its answer, when its certificate chains to
/// `root` and names the domain.
async fn presented(port: u16, domain: &str, root: &str) -> Option<(String, String)> {
    #[expect(clippy::disallowed_methods, reason = "loopback test HTTP client")]
    let client = reqwest::Client::builder()
        .no_proxy()
        .tls_certs_only([reqwest::Certificate::from_pem(root.as_bytes()).unwrap()])
        .tls_info(true)
        .resolve(domain, ([127, 0, 0, 1], port).into())
        .timeout(SETTLE)
        .build()
        .unwrap();
    let answer = client
        .get(format!("https://{domain}:{port}/"))
        .send()
        .await
        .ok()?;
    let leaf = answer
        .extensions()
        .get::<reqwest::tls::TlsInfo>()?
        .peer_certificate()
        .map(orbit_proto::pki::sha256_hex)?;
    Some((leaf, answer.text().await.ok()?))
}

/// [`presented`] once the last change settled on what `wanted` accepts.
async fn settles(port: u16, domain: &str, root: &str, wanted: impl Fn(&str) -> bool) -> String {
    let settled = async {
        loop {
            if let Some((leaf, body)) = presented(port, domain, root).await
                && wanted(&leaf)
            {
                return (leaf, body);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let (leaf, body) = tokio::time::timeout(SETTLE, settled)
        .await
        .unwrap_or_else(|_| panic!("{domain} never presented the certificate"));
    assert_eq!(body, "tool");
    leaf
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_private_site_presents_its_public_certificate_until_it_is_taken_back() {
    #[expect(deprecated, reason = "Use the same provider as the agent")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let live = Live::start().await;
    let (domain, public) = ("tool.example.com", PublicAuthority::new());
    let (tool, other) = (backend("tool").await, backend("other").await);
    let https = live.caddy.base().https_port;
    let sites = |certificate: Option<&orbit_proto::pki::PublicCertificate>| {
        let mut site = custom(1, domain, tool);
        site.certificate = certificate.cloned();
        vec![site, custom(2, "other.orbit", other)]
    };
    live.caddy.reconcile(sites(None), &[]).await.unwrap();
    let authority = live.caddy.admin().authority(build::AUTHORITY);
    let fleet = authority.await.unwrap().root_certificate;
    settles(https, domain, &fleet, |_| true).await;
    assert!(presented(https, domain, &public.root).await.is_none());
    let untouched = live.caddy.admin().route("route-2").await.unwrap();

    // The first certificate, and the one of its renewal.
    for _ in 0..2 {
        let (certificate, leaf) = public.issue(domain);
        live.caddy
            .reconcile(sites(Some(&certificate)), &[])
            .await
            .unwrap();
        settles(https, domain, &public.root, |got| got == leaf).await;
        assert!(presented(https, domain, &fleet).await.is_none());
    }
    assert_eq!(
        live.caddy.admin().route("route-2").await.unwrap(),
        untouched
    );
    serves(live.http, "other.orbit", 200, "other").await;

    // Caddy refuses a key of another certificate, and the site keeps what it presents.
    let served = settles(https, domain, &public.root, |_| true).await;
    let (mut broken, _) = public.issue(domain);
    broken.key = public.issue(domain).0.key;
    let error = live
        .caddy
        .reconcile(sites(Some(&broken)), &[])
        .await
        .unwrap_err();
    assert!(!error.contains("PRIVATE KEY"), "{error}");
    settles(https, domain, &public.root, |got| got == served).await;

    // Only root and Caddy's own user read the key on the node, and Caddy's log has none of it.
    use std::os::unix::fs::PermissionsExt as _;
    for path in ["agent/caddy.json", "home/caddy/autosave.json"] {
        let path = live.path().join(path);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("PRIVATE KEY")
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", path.display());
    }
    let log = live.log.0.lock().unwrap().join("\n");
    assert!(!log.contains("PRIVATE KEY"), "{log}");

    live.caddy.reconcile(sites(None), &[]).await.unwrap();
    settles(https, domain, &fleet, |_| true).await;
}

/// Back from a public certificate, a client that trusts the Fleet Root CA accepts the site's own one, though Caddy had made one
/// before that a CA without the name signed.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_site_back_on_its_own_authority_presents_a_certificate_of_the_renewed_ca() {
    #[expect(deprecated, reason = "Use the same provider as the agent")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let live = Live::start().await;
    install_fleet_pki_for(&live, &["orbit"]).await;
    let (domain, public) = ("tool.example.com", PublicAuthority::new());
    let fleet = include_str!("../../hub-core/src/pki_fixtures/throwaway-root.crt");
    let (tool, other) = (backend("tool").await, backend("tool").await);
    let https = live.caddy.base().https_port;
    let sites = |certificate: Option<&orbit_proto::pki::PublicCertificate>| {
        let mut site = custom(1, domain, tool);
        site.certificate = certificate.cloned();
        vec![site, custom(2, "other.orbit", other)]
    };
    live.caddy.reconcile(sites(None), &[]).await.unwrap();
    live.certificate(domain).await;
    settles(https, "other.orbit", fleet, |_| true).await;
    assert!(presented(https, domain, fleet).await.is_none());

    let (certificate, leaf) = public.issue(domain);
    live.caddy
        .reconcile(sites(Some(&certificate)), &[])
        .await
        .unwrap();
    settles(https, domain, &public.root, |got| got == leaf).await;
    install_fleet_pki_for(&live, &["orbit", domain]).await;
    settles(https, domain, &public.root, |got| got == leaf).await;
    live.caddy.reconcile(sites(None), &[]).await.unwrap();
    settles(https, domain, fleet, |_| true).await;
    settles(https, "other.orbit", fleet, |_| true).await;
}

/// A trusted certificate opens nothing: a visitor from outside the site's network completes TLS and gets no answer.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_public_certificate_brings_nobody_from_outside_to_the_upstream() {
    #[expect(deprecated, reason = "Use the same provider as the agent")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let live = Live::start().await;
    let (domain, public) = ("tool.example.com", PublicAuthority::new());
    let tool = backend("tool").await;
    let https = live.caddy.base().https_port;
    let (certificate, _) = public.issue(domain);
    let site = |network: &str| {
        let mut site = custom(1, domain, tool);
        site.certificate = Some(certificate.clone());
        site.clients = vec![network.into()];
        site
    };
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("192.0.2.1:9").unwrap();
    let address = socket.local_addr().unwrap().ip();
    assert!(!address.is_loopback());
    let ca = live.path().join("public.crt");
    std::fs::write(&ca, &public.root).unwrap();
    let visit = |forwarded: &str| {
        let out = std::process::Command::new("curl")
            .args([
                "-s",
                "--noproxy",
                "*",
                "-m",
                "5",
                "-w",
                " %{ssl_verify_result} %{http_code}",
            ])
            .args(["-H", &format!("X-Forwarded-For: {forwarded}"), "--cacert"])
            .arg(&ca)
            .args(["--resolve", &format!("{domain}:{https}:{address}")])
            .arg(format!("https://{domain}:{https}/"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let network = format!("{address}/32");
    live.caddy
        .reconcile(vec![site(&network)], &[])
        .await
        .unwrap();
    let inside = async {
        while visit("192.0.2.9") != "tool 0 200" {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let admitted = tokio::time::timeout(SETTLE, inside).await;
    assert!(admitted.is_ok(), "{:?}", visit("192.0.2.9"));
    live.caddy
        .reconcile(vec![site("10.44.0.0/24")], &[])
        .await
        .unwrap();
    let outside = async {
        while visit("10.44.0.5") != " 0 000" {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    let refused = tokio::time::timeout(SETTLE, outside).await;
    assert!(refused.is_ok(), "{:?}", visit("10.44.0.5"));
    assert_eq!(visit("10.44.0.5"), " 0 000", "whatever it claims");
}
