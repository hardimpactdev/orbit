//! Whether a site can be reached before a Caddy, the Router or DNS brings anyone to it: the ways of Routes and of Cluster changes
//! on nodes with strict access. The rest of the Cluster's proofs, and every helper, are in the parent module.

use super::*;

/// The Router's site works by the proxy it kept, and the member denies the address it would use without. No change of the
/// Cluster's other private names may start: each would replace that proxy. Once the way is open both go through.
#[laravel::test(app = router_agent)]
async fn a_member_change_waits_until_the_router_can_let_go_of_a_detached_member(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    let joining = route_id("joining.prod").await;
    strict_member(&s).await;
    detached_behind_the_router(&s, &refuses, &[]).await;
    let rule = deny(&s, WIREGUARD).await;

    let agent = s.bus.agent().unwrap();
    let sent = || {
        let runs = agent.runs().into_iter();
        let caddy = [
            action::CLUSTER_CADDY_CONFIGURE,
            action::ROUTE_CADDY_CONVERGE,
            action::ROUTE_CADDY_SWITCH,
        ];
        runs.filter(|run| caddy.contains(&run.kind.as_str()) || carries_zone(run))
            .count()
    };
    let rename = async || {
        let body = Some(json!({"domain": "renamed.prod"}));
        let path = format!("/api/v1/routes/{joining}");
        router_operation(&s, Method::PATCH, &path, body, "route.update").await
    };
    let create = async || {
        let body = Some(route_body("joining", "beside.prod"));
        router_operation(&s, Method::POST, "/api/v1/routes", body, "route.create").await
    };
    let (orders, zone) = (sent(), zone_answer(&s).await);
    for op in [rename().await, create().await] {
        assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
        let error = op["error"].as_str().unwrap();
        assert!(error.contains("denies 443/tcp to 10.44.0.10"), "{error}");
    }
    restart(&s).await;
    let mut settled = None;
    while settled.is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let recovery = "SELECT error_code FROM operations WHERE kind = 'route.caddy_converge'";
        let code = db::sql(recovery).unwrap().scalar::<Option<String>>().await;
        settled = code.unwrap().flatten();
    }
    assert_eq!(settled.as_deref(), Some("firewall.path_not_open"));
    // Neither Caddy got an order, no record changed, and DNS answers as before.
    assert_eq!((sent(), zone_answer(&s).await), (orders, zone));
    let route = db::routes::get(joining).await.unwrap().unwrap();
    assert_eq!(
        (route.domain.as_str(), route.status.as_str()),
        ("joining.prod", "active")
    );
    let refused = db::routes::by_domain("beside.prod").await.unwrap().unwrap();
    assert_eq!(refused.status, "failed");
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    assert_eq!(pending().await, ["router"]);

    admit(&s, rule).await;
    for op in [rename().await, create().await] {
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "existing.prod"), Value::Null);
    assert_eq!(upstream(&config, "joining.prod"), Value::Null);
    let zone = served_zone(&s);
    for name in ["renamed.prod", "beside.prod"] {
        assert_eq!(upstream(&config, name), "192.168.6.12:443");
        let admits = caddies.admits("joining", route_id(name).await).pop();
        let router = [WIREGUARD, LAN].map(str::to_owned).to_vec();
        assert_eq!(admits.unwrap(), Some(router), "{name}");
        let suffix = zone["suffixes"]["prod"].as_str();
        assert_eq!(zone["records"][name].as_str().or(suffix), Some(WIREGUARD));
    }
    assert!(pending().await.is_empty());
}

/// The LAN way that a kept proxy uses is denied, and the one without it is open: the next change recovers the Router by itself.
#[laravel::test(app = router_agent)]
async fn the_next_member_change_recovers_a_router_whose_new_way_is_open(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    strict_member(&s).await;
    detached_behind_the_router(&s, &refuses, &[]).await;
    deny(&s, LAN).await;
    private_route(&s, "joining", "beside.prod").await;
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert!(pending().await.is_empty());
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "beside.prod"), "192.168.6.12:443");
}

/// A detached member comes back while the Router still has its proxy and could not do without it. The dial never changes.
#[laravel::test(app = router_agent)]
async fn a_member_rejoins_a_router_that_missed_its_detachment(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    strict_member(&s).await;
    detached_behind_the_router(&s, &refuses, &[]).await;
    deny(&s, WIREGUARD).await;
    let since = caddies.dials("router", id).len();
    let path = "/api/v1/clusters/1/nodes/existing";
    // The first try fails after the Router took the configuration. It keeps the proxy all the same.
    app.resolve::<RefusedUpstream>().await.set(OVER_LAN);
    let op = router_operation(&s, Method::PUT, path, None, "cluster.node_add").await;
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    assert_eq!(pending().await, ["router"]);
    let op = router_operation(&s, Method::PUT, path, None, "cluster.node_add").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let dials = caddies.dials("router", id).split_off(since);
    assert!(!dials.is_empty());
    assert!(
        dials.iter().all(|dial| dial.as_deref() == Some(OVER_LAN)),
        "{dials:?}"
    );
    assert!(pending().await.is_empty());
    let member = caddies.admits("existing", route_id("existing.prod").await);
    let router = [WIREGUARD, LAN].map(str::to_owned).to_vec();
    assert_eq!(member.last().unwrap(), &Some(router));
}

/// A detach or a deactivation that a site of the Router would not survive: the detach is refused before anything changed, and the
/// deactivated Router keeps its proxies until the way without them is open.
#[laravel::test(app = router_agent)]
async fn a_site_of_the_router_outlives_a_detach_and_a_deactivation(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let id = front(&s, "router", "live.example.test").await;
    strict_member(&s).await;
    let rule = deny(&s, WIREGUARD).await;
    let agent = s.bus.agent().unwrap();
    let before = membership_steps(&s, 0).len();
    let op = detach_existing(&s).await;
    assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
    assert_eq!(membership_steps(&s, 0).len(), before);
    let cluster = clusters::for_member("existing").await.unwrap();
    assert!(cluster.is_some() && pending().await.is_empty());

    let path = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let error = op["result"]["withdrawn"]["error"].as_str().unwrap();
    assert!(error.contains("denies 443/tcp to 10.44.0.10"), "{error}");
    assert_eq!(pending().await, ["router"]);
    // Nobody's firewall changes for it.
    assert!(clusters::departing_mail_holders().await.unwrap().is_empty());
    let converge = async || {
        let (body, path) = (json!({"node": "router"}), "/api/v1/routes/converge");
        router_operation(&s, Method::POST, path, Some(body), "route.caddy_converge").await
    };
    let op = converge().await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    assert_eq!(pending().await, ["router"]);
    // The Cluster can come back over the configuration that was kept.
    activate(&s).await;
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    assert!(pending().await.is_empty());

    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert!(op["result"]["withdrawn"]["error"].is_string(), "{op}");
    admit(&s, rule).await;
    let before = agent.runs().len();
    let op = converge().await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert!(
        configurations(&agent.runs().split_off(before), "router")[0]
            .1
            .is_null()
    );
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert!(pending().await.is_empty());
    let dials = caddies.dials("router", id);
    let first = dials
        .iter()
        .position(|dial| dial.as_deref() == Some(BY_NAME));
    let created = dials.iter().position(Option::is_some).unwrap();
    assert!(
        dials[created..first.unwrap()]
            .iter()
            .all(|dial| dial.as_deref() == Some(OVER_LAN))
    );
}

/// A candidate serves a site by the private DNS. Its own proxy would dial the member over the LAN, which that denies: the
/// activation and the Router change are refused before the candidate gets anything.
#[laravel::test(app = router_agent)]
async fn a_router_candidate_keeps_the_dials_of_its_sites_on_refusal(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    db::set_role("joining", "ingress", "active", Utc::now())
        .await
        .unwrap();
    let id = front(&s, "joining", "live.example.test").await;
    assert_eq!(dialled(&caddies, "joining", id), BY_NAME);
    strict_member(&s).await;
    let rule = deny(&s, "192.168.6.12").await;
    let before = membership_steps(&s, 0).len();
    let set = async || {
        let path = "/api/v1/clusters/1/router/joining";
        router_operation(&s, Method::PUT, path, None, "cluster.router_set").await
    };
    let op = set().await;
    assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
    assert_eq!(membership_steps(&s, 0).len(), before);
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.active_router(), Some("router"));
    admit(&s, rule).await;
    let op = set().await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(dialled(&caddies, "joining", id), OVER_LAN);
    assert!(pending().await.is_empty());
}

/// F5: the last private Route of a Cluster without a TLD gets a public name, and the Router misses that. The old name leaves the
/// zone before the Router loses its proxy.
#[laravel::test(app = router_agent)]
async fn a_recovered_router_takes_the_last_private_name_out_of_dns(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    live_cluster(&s).await;
    without_tld().await;
    let caddies = app.resolve::<Caddies>().await;
    let zone = app.resolve::<HeldZone>().await;
    let refuses = app.resolve::<Refuses>().await;
    private_route(&s, "existing", "other.orbit").await;
    let destroy = format!("/api/v1/routes/{}", route_id("other.orbit").await);
    let op = router_operation(&s, Method::DELETE, &destroy, None, "route.destroy").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(zone.answer("existing.prod").as_deref(), Some(WIREGUARD));

    refuses.set(Some("router"));
    let path = format!("/api/v1/routes/{}", route_id("existing.prod").await);
    let body = Some(json!({"domain": "shop.example.test", "publication": "public"}));
    let op = router_operation(&s, Method::PATCH, &path, body, "route.update").await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    let route = db::routes::by_domain("shop.example.test").await.unwrap();
    assert_eq!(route.unwrap().publication, "public");
    assert_eq!(pending().await, ["router"]);
    refuses.set(Some("dns"));
    restart(&s).await;
    let proxy = || caddies.proxy("router", "existing.prod");
    assert_eq!(proxy().as_deref(), Some(OVER_LAN));
    assert_eq!(pending().await, ["router"]);

    refuses.set(None);
    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    restart(&s).await;
    assert_eq!(zone.answer("existing.prod"), None);
    let stored = db::vpn::cluster_answers().await.unwrap();
    assert!(
        stored.iter().all(|answer| answer.names.is_empty()),
        "{stored:?}"
    );
    let runs = agent.runs().split_off(before);
    let gone = runs.iter().position(|run| {
        carries_zone(run) && run.params["dns"]["records"]["existing.prod"].is_null()
    });
    let withdrawn = configurations(&runs, "router").remove(0);
    assert!(gone.unwrap() < withdrawn.0);
    assert_eq!(proxy(), None);
    assert_eq!(withdrawn.1["proxies"], json!([]));
    assert!(pending().await.is_empty());
}

/// F6: the `dns` holder refuses the zone of a detach, or applies it and its answer is lost. The membership comes back, and what it
/// owes stays on record: the Router's answer from the holder itself, then the member's rule for the Router alone.
#[laravel::test(app = router_agent)]
async fn a_failed_detach_owes_the_routers_answer_and_the_members_rule(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let zone = app.resolve::<HeldZone>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    let agent = s.bus.agent().unwrap();
    let faults = [("dns", WIREGUARD), ("dns lost", "10.44.0.11")];
    for (turn, (fault, served)) in faults.into_iter().chain(faults).enumerate() {
        // First the hub's own order carries the zone, then the holder has one for it.
        if turn == faults.len() {
            let known = orbit_proto::state::KnownRoles {
                known_roles: Some(orbit_proto::ROLES.iter().map(|&r| r.to_owned()).collect()),
                capabilities: vec![orbit_proto::DNS_CONVERGE_CAPABILITY.into()],
                ..Default::default()
            };
            s.node_states.record_known_roles("vpn", known);
        }
        refuses.set(Some(fault));
        let op = detach_existing(&s).await;
        assert_eq!(op["error_code"], "test.refused", "{op}");
        assert!(clusters::for_member("existing").await.unwrap().is_some());
        assert_eq!(zone.answer("existing.prod").as_deref(), Some(served));
        // Both ways in, for whichever answer is out there.
        let open = async || {
            let admits = admitted(&caddies, "existing", "existing.prod").await;
            assert_eq!(admits, [""; 0], "{fault}");
            let proxy = caddies.proxy("router", "existing.prod");
            assert_eq!(proxy.as_deref(), Some(OVER_LAN));
            assert_eq!(pending().await, ["router", "rule:existing"], "{fault}");
        };
        open().await;
        refuses.set(Some("dns"));
        restart(&s).await;
        open().await;

        refuses.set(None);
        let before = agent.runs().len();
        restart(&s).await;
        let runs = agent.runs().split_off(before);
        let confirmed = runs.iter().position(carries_zone).expect(fault);
        let own = runs[confirmed].kind == orbit_proto::action::DNS_CONVERGE;
        assert_eq!(own, turn >= faults.len());
        assert_eq!(zone.answer("existing.prod").as_deref(), Some(WIREGUARD));
        assert!(confirmed < configurations(&runs, "existing").remove(0).0);
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [WIREGUARD, LAN], "{fault}");
        assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
        assert!(pending().await.is_empty());
        let before = agent.runs().len();
        restart(&s).await;
        assert_eq!(agent.runs().len(), before, "{fault}");
    }
}

/// F6: another node joins before anything recovered a detach that the `dns` holder did not confirm. While it still refuses, the
/// join is refused too. Then the holder confirms the Router's answer, and only after that the member admits the Router alone.
#[laravel::test(app = router_agent)]
async fn a_later_join_settles_a_failed_detach_first(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let zone = app.resolve::<HeldZone>().await;
    let refuses = app.resolve::<Refuses>().await;
    let agent = s.bus.agent().unwrap();
    for (fault, served) in [("dns", WIREGUARD), ("dns lost", "10.44.0.11")] {
        refuses.set(Some(fault));
        let op = detach_existing(&s).await;
        assert_eq!(op["error_code"], "test.refused", "{op}");
        assert_eq!(zone.answer("existing.prod").as_deref(), Some(served));
        refuses.set(Some("dns"));
        let op = join(&s, "fresh").await;
        assert_eq!(op["error_code"], "test.refused", "{op}");
        assert!(clusters::for_member("fresh").await.unwrap().is_none());
        assert_eq!(pending().await, ["router", "rule:existing"], "{fault}");
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [""; 0], "{fault}");
        let proxy = || caddies.proxy("router", "existing.prod");
        assert_eq!(proxy().as_deref(), Some(OVER_LAN));

        refuses.set(None);
        let before = agent.runs().len();
        let op = join(&s, "fresh").await;
        assert_eq!(op["status"], "succeeded", "{op}");
        let runs = agent.runs().split_off(before);
        let confirmed = runs.iter().position(carries_zone).expect(fault);
        assert!(confirmed < configurations(&runs, "existing").remove(0).0);
        assert_eq!(zone.answer("existing.prod").as_deref(), Some(WIREGUARD));
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [WIREGUARD, LAN], "{fault}");
        assert_eq!(proxy().as_deref(), Some(OVER_LAN));
        assert_idle(&s).await;
        let body = Some(json!({"force": true}));
        let op = router_operation(
            &s,
            Method::DELETE,
            FRESH_MEMBER,
            body,
            "cluster.node_remove",
        )
        .await;
        assert_eq!(op["status"], "succeeded", "{op}");
    }
}

/// F8: an ordinary member owes its rule and has a site that proxies to another owner's name. It never was a Router, so that owner
/// neither admits it nor believes its headers.
#[laravel::test(app = router_agent)]
async fn a_member_that_owes_its_rule_is_no_router_to_the_others(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    live_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    private_route(&s, "joining", "joins.orbit").await;
    front(&s, "joining", "live.example.test").await;
    refuses.set(Some("joining"));
    let op = join(&s, "joining").await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    restart(&s).await;
    assert_eq!(pending().await, ["rule:joining"]);
    for name in ["extra.prod", "more.prod"] {
        private_route(&s, "existing", name).await;
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [WIREGUARD, LAN]);
        assert_eq!(caddies.trusted("existing"), [WIREGUARD, LAN]);
        restart(&s).await;
        assert_eq!(pending().await, ["rule:joining"]);
    }
    refuses.set(None);
    restart(&s).await;
    assert_eq!(caddies.trusted("existing"), [WIREGUARD, LAN]);
    assert_idle(&s).await;
}

#[laravel::test(app = router_agent)]
async fn a_deactivation_takes_a_missed_last_name_out_of_dns(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    let change = (
        Method::POST,
        "/api/v1/clusters/1/deactivate",
        "cluster.deactivate",
    );
    takes_the_name_out(&app, &s, change).await;
}

#[laravel::test(app = router_agent)]
async fn a_later_join_takes_a_missed_last_name_out_of_dns(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    let change = (Method::PUT, FRESH_MEMBER, "cluster.node_add");
    takes_the_name_out(&app, &s, change).await;
}

/// F7: the owner behind the Router's site is an ingress node. A deactivation keeps strangers away from its private site, and lets
/// the Router in over the LAN for as long as that one keeps the proxy.
#[laravel::test(app = router_agent)]
async fn a_deactivated_routers_site_reaches_an_ingress_owner_until_it_let_go(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    make_ingress("existing").await;
    let id = front(&s, "router", "live.example.test").await;
    let existing = route_id("existing.prod").await;
    let since = caddies.admits("existing", existing).len();
    refuses.set(Some("router"));
    let path = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert!(op["result"]["withdrawn"]["error"].is_string(), "{op}");
    for _ in 0..2 {
        assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
        let admits = caddies.admits("existing", existing).split_off(since);
        assert!(!admits.is_empty());
        for sources in admits.iter().flatten() {
            assert!(sources.contains(&LAN.to_owned()), "{admits:?}");
            let known = [NETWORK, WIREGUARD, LAN];
            assert!(
                sources.iter().all(|at| known.contains(&at.as_str())),
                "{admits:?}"
            );
        }
        // The Router has its proxies to drop, and the owner the exception for it.
        assert_eq!(pending().await, ["router", "rule:existing"]);
        restart(&s).await;
    }
    refuses.set(None);
    let before = s.bus.agent().unwrap().runs().len();
    restart(&s).await;
    let runs = s.bus.agent().unwrap().runs().split_off(before);
    assert!(configurations(&runs, "router")[0].0 < configurations(&runs, "existing")[0].0);
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;
}

/// F9: an ingress member leaves. It admits the Router over the LAN while that one has the proxy, and WireGuard alone afterwards. If
/// it misses that last step it is asked again, and no Router gets in through the firewall for it.
#[laravel::test(app = router_agent)]
async fn a_detached_ingress_member_ends_with_wireguard_alone(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    make_ingress("existing").await;
    let id = front(&s, "router", "live.example.test").await;
    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    let op = detach_existing(&s).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let runs = agent.runs().split_off(before);
    let rules = configurations(&runs, "existing");
    let withdrawn = configurations(&runs, "router").remove(0).0;
    let [(opened, both), (closed, alone)] = &rules[..] else {
        panic!("{rules:?}");
    };
    assert!(*opened < withdrawn && withdrawn < *closed);
    assert!(sources(both).contains(&LAN) && sources(both).contains(&NETWORK));
    assert_eq!(sources(alone), [NETWORK]);
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;

    let op = join(&s, "existing").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    agent.hold_kind(orbit_proto::action::VPN_CONVERGE);
    let path = "/api/v1/clusters/1/nodes/existing";
    let (status, reply) = call(&s, Method::DELETE, path, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    refuses.set(Some("existing"));
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    for _ in 0..2 {
        assert_eq!(dialled(&caddies, "router", id), BY_NAME);
        assert_eq!(pending().await, ["rule:existing"]);
        assert!(clusters::departing_mail_holders().await.unwrap().is_empty());
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert!(admits.contains(&LAN.to_owned()), "{admits:?}");
        restart(&s).await;
    }
    refuses.set(None);
    restart(&s).await;
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;

    // It is the Router that misses the end: its site still comes over the LAN, and so may it.
    let op = join(&s, "existing").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    detached_behind_the_router(&s, &refuses, &["existing"]).await;
    refuses.set(Some("router"));
    for _ in 0..2 {
        assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [NETWORK, WIREGUARD, LAN]);
        assert_eq!(pending().await, ["router", "rule:existing"]);
        restart(&s).await;
    }
    refuses.set(None);
    restart(&s).await;
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;
}

#[laravel::test(app = router_agent)]
async fn a_denied_way_keeps_an_ingress_owner_open_to_the_deactivated_router(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    deactivated_with_a_denied_way(&app, Facing::Ingress).await;
}

#[laravel::test(app = router_agent)]
async fn a_denied_way_keeps_a_public_owner_open_to_the_deactivated_router(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    deactivated_with_a_denied_way(&app, Facing::PublicRoute).await;
}

/// F7: the Router is offline. The deactivation finishes without it, and the ingress owner still knows the way it comes back by.
#[laravel::test(app = router_agent)]
async fn an_offline_router_is_deactivated_and_finds_its_way_back(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    make_ingress("existing").await;
    let id = front(&s, "router", "live.example.test").await;
    let seen = async |at| {
        crate::presence::test_seen("router", "0.1.0", at)
            .await
            .unwrap();
    };
    seen(Utc::now() - chrono::TimeDelta::minutes(1)).await;
    refuses.set(Some("router"));
    let path = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.state, clusters::State::Inactive);
    assert_eq!(cluster.router_status.as_deref(), Some("active"));
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    let admits = admitted(&caddies, "existing", "existing.prod").await;
    assert_eq!(admits, [NETWORK, WIREGUARD, LAN]);
    seen(Utc::now()).await;
    refuses.set(None);
    restart(&s).await;
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;
}

/// The candidate of a Router change fails its probe and then keeps its proxies, too. The member that its site dials by them goes on
/// admitting it beside the Router until the same request got further.
#[laravel::test(app = router_agent)]
async fn a_candidate_that_keeps_its_proxies_stays_admitted(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let agent = s.bus.agent().unwrap();
    let id = front(&s, "joining", "live.example.test").await;
    let path = "/api/v1/clusters/1/router/joining";
    agent.hold_kind(orbit_proto::action::CLUSTER_ROUTER_PROBE);
    app.resolve::<RefusedUpstream>().await.set(OVER_LAN);
    let (status, reply) = call(&s, Method::PUT, path, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    refuses.set(Some("joining"));
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    assert_eq!(dialled(&caddies, "joining", id), OVER_LAN);
    let both = [WIREGUARD, "10.44.0.12", LAN, "192.168.6.12"];
    assert_eq!(admitted(&caddies, "existing", "existing.prod").await, both);
    refuses.set(None);
    let op = router_operation(&s, Method::PUT, path, None, "cluster.router_set").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(dialled(&caddies, "joining", id), OVER_LAN);
    let admits = admitted(&caddies, "existing", "existing.prod").await;
    assert_eq!(admits, ["10.44.0.12", "192.168.6.12"]);
    assert_idle(&s).await;
}

/// F9 on the way of the Router itself: a private site is proxied by the Router once it is on record. A strict member that denies the
/// Router gets no new one, before anything goes to its Caddy, and one with another domain keeps the site it has.
#[laravel::test(app = router_agent)]
async fn a_private_site_waits_until_its_member_admits_the_router(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    strict_member(&s).await;
    let settings = orbit_proto::RoleSettings {
        caddy_https_port: Some(8443),
        ..Default::default()
    };
    db::node_settings::set_settings("existing", &settings)
        .await
        .unwrap();
    let rule = deny(&s, LAN).await;
    db::sql("UPDATE firewall_rules SET port = '8443' WHERE id = ?1")
        .unwrap()
        .bind(rule)
        .statement()
        .await
        .unwrap();
    orbit_hub_core::firewall::exposures::refresh(&s).await;
    let existing = route_id("existing.prod").await;
    let create = async || {
        let body = Some(route_body("existing", "beside.prod"));
        router_operation(&s, Method::POST, "/api/v1/routes", body, "route.create").await
    };
    let rename = async || {
        let body = Some(json!({"domain": "renamed.prod"}));
        let path = format!("/api/v1/routes/{existing}");
        router_operation(&s, Method::PATCH, &path, body, "route.update").await
    };
    let agent = s.bus.agent().unwrap();
    let sites = || {
        let runs = agent.runs().into_iter();
        runs.filter(|run| {
            run.kind.starts_with("route.") || run.kind.starts_with("cluster.") || carries_zone(run)
        })
        .count()
    };
    let (orders, zone) = (sites(), zone_answer(&s).await);
    for op in [create().await, rename().await] {
        assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
        let error = op["error"].as_str().unwrap();
        assert!(error.contains("denies 8443/tcp"), "{error}");
    }
    assert_eq!((sites(), zone_answer(&s).await), (orders, zone));
    let kept = db::routes::get(existing).await.unwrap().unwrap();
    assert_eq!((&*kept.domain, &*kept.status), ("existing.prod", "active"));
    let refused = db::routes::by_domain("beside.prod").await.unwrap().unwrap();
    assert_eq!(refused.status, "failed");
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    // The way to another member is another matter.
    private_route(&s, "joining", "other.prod").await;

    admit(&s, rule).await;
    for op in [create().await, rename().await] {
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    let config = last_config(&s, "router");
    for name in ["renamed.prod", "beside.prod"] {
        assert_eq!(upstream(&config, name), "192.168.6.11:8443");
    }
}

/// A Router that missed its last configuration takes it before a new site is checked, so that the check is about the way its Caddy
/// will dial. When it has to keep the earlier one, a strict member refuses the site and Caddy gets nothing.
#[laravel::test(app = router_agent)]
async fn a_new_site_of_an_outdated_router_is_checked_by_its_next_dial(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let live = front(&s, "router", "live.example.test").await;
    let outside = "http://203.0.113.20:8080";
    let other = public_site(&s, "router", "other.example.test", outside).await;
    strict_member(&s).await;
    detached_behind_the_router(&s, &refuses, &[]).await;
    let rule = deny(&s, WIREGUARD).await;
    let create = async || {
        let body = json!({"node": "router", "domain": "next.example.test",
            "publication": "public", "upstream": "https://existing.prod"});
        router_operation(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(body),
            "route.create",
        )
        .await
    };
    let switch = async || {
        let body = Some(json!({"upstream": "https://existing.prod"}));
        let path = format!("/api/v1/routes/{other}");
        router_operation(&s, Method::PATCH, &path, body, "route.update").await
    };
    let orders = || {
        let runs = s.bus.agent().unwrap().runs().into_iter();
        runs.filter(|run| run.kind.starts_with("route.") || run.kind.starts_with("cluster."))
            .count()
    };
    let before = orders();
    for op in [create().await, switch().await] {
        assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
    }
    assert_eq!(orders(), before);
    let kept = db::routes::get(other).await.unwrap().unwrap();
    assert_eq!(kept.upstream.as_deref(), Some(outside));
    assert_eq!(dialled(&caddies, "router", live), OVER_LAN);
    assert_eq!(pending().await, ["router"]);

    admit(&s, rule).await;
    for op in [switch().await, create().await] {
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    assert!(pending().await.is_empty());
    for id in [live, other, route_id("next.example.test").await] {
        assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    }
}

/// How many orders went to a Caddy or brought the `dns` holder a zone.
fn published(s: &TestState) -> usize {
    let runs = s.bus.agent().unwrap().runs().into_iter();
    let counts = |run: &crate::bus::fake::Run| {
        run.kind.starts_with("route.") || run.kind.starts_with("cluster.") || carries_zone(run)
    };
    runs.filter(counts).count()
}

/// The strict member denies the Router's way in.
fn denied_router(op: &Value) {
    assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
    let error = op["error"].as_str().unwrap();
    assert!(error.contains("denies 443/tcp to 192.168.6.10"), "{error}");
}

/// Sends a Route change whose order of `kind` waits for its receipt, and says whether the change holds its Cluster by then.
async fn holds_cluster(s: &TestState, method: Method, path: &str, body: Value, kind: &str) -> bool {
    use crate::locks::{Key, ResourceKind};

    let agent = s.bus.agent().unwrap();
    agent.hold_kind(kind);
    let (status, reply) = call(s, method, path, Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    let held = s.locks.held(&Key::new(ResourceKind::Cluster, "1"));
    s.bus.release_held();
    agent.hold(false);
    let op = crate::api::tests::finished(s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    held
}

/// A private site gets another upstream on its own node. The Router and DNS have nothing to follow, but visitors still come through the
/// Router: a strict member that denies it keeps the upstream it serves.
#[laravel::test(app = router_agent)]
async fn a_private_upstream_changes_only_while_its_member_admits_the_router(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    private_route(&s, "existing", "beside.prod").await;
    strict_member(&s).await;
    let id = route_id("beside.prod").await;
    let before = db::routes::get(id).await.unwrap().unwrap();
    let path = format!("/api/v1/routes/{id}");
    let body = json!({"upstream": "http://127.0.0.1:9090"});

    let rule = deny(&s, LAN).await;
    let orders = published(&s);
    let patch = Some(body.clone());
    let op = router_operation(&s, Method::PATCH, &path, patch, "route.update").await;
    denied_router(&op);
    assert_eq!(published(&s), orders);
    assert_eq!(db::routes::get(id).await.unwrap().unwrap(), before);
    assert_eq!(dialled(&caddies, "existing", id), "127.0.0.1:8080");
    assert_eq!(db::held_paths::list().await.unwrap(), []);

    admit(&s, rule).await;
    let switch = orbit_proto::action::ROUTE_CADDY_SWITCH;
    assert!(holds_cluster(&s, Method::PATCH, &path, body, switch).await);
    assert_eq!(dialled(&caddies, "existing", id), "127.0.0.1:9090");
    // Neither the Router nor DNS had anything to follow.
    assert_eq!(published(&s), orders + 1);
}

/// The same for a private Route that switches to another Instance: refused, the Route and both Instances are as they were.
#[laravel::test(app = router_agent)]
async fn a_private_target_changes_only_while_its_member_admits_the_router(app: Application) {
    use db::instances::{self as idb, status};

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let now = Utc::now();
    let first = orbit_hub_test_support::instance_on("existing", "tool", "laravel-app", "failed");
    let first = first.await;
    let next = idb::NewInstance {
        project_id: idb::get(first).await.unwrap().unwrap().project_id,
        node: "existing".into(),
        worker_node: None,
        name: "next".into(),
        branch: Some("next".into()),
        root: None,
        domain: None,
        source_instance_id: None,
        environment: serde_json::Map::new(),
    };
    let next = idb::insert(&next, now).await.unwrap().id;
    idb::set_container(next, "instance-2", "10.253.0.21", "next", "abc1234", now)
        .await
        .unwrap();
    idb::set_status(next, status::ACTIVE, now).await.unwrap();
    // Its node saves the domain for the next wake, and no `.env` is written.
    idb::set_power(next, idb::power::ASLEEP, now).await.unwrap();
    let route = db::routes::NewRoute {
        domain: "tool.prod".into(),
        publication: "private".into(),
        node: "existing".into(),
        instance_id: Some(first),
        web_root: None,
        upstream: None,
    };
    let id = db::routes::insert(&route, now).await.unwrap().unwrap();
    db::routes::set_status(id, "active", now).await.unwrap();
    strict_member(&s).await;
    let records = async || {
        let route = db::routes::get(id).await.unwrap().unwrap();
        let mut instances = Vec::new();
        for id in [first, next] {
            let instance = idb::get(id).await.unwrap().unwrap();
            instances.push((instance.status, instance.domain, instance.environment));
        }
        (route, instances)
    };
    let before = records().await;
    let path = format!("/api/v1/routes/{id}/target");
    let body = json!({"instance_id": next});

    let rule = deny(&s, LAN).await;
    let orders = s.bus.agent().unwrap().runs().len();
    let put = Some(body.clone());
    let op = router_operation(&s, Method::PUT, &path, put, "route.target_set").await;
    denied_router(&op);
    let runs = s.bus.agent().unwrap().runs().split_off(orders);
    // Peers that follow the fixture's Cluster on WireGuard are another matter.
    let of_the_change = |run: &&crate::bus::fake::Run| {
        let families = ["route.", "cluster.", "instance."];
        families.iter().any(|family| run.kind.starts_with(family)) || carries_zone(run)
    };
    let sent: Vec<_> = runs.iter().filter(of_the_change).collect();
    assert!(sent.is_empty(), "{sent:?}");
    assert!(records().await == before);
    assert_eq!(db::held_paths::list().await.unwrap(), []);

    admit(&s, rule).await;
    let converge = orbit_proto::action::ROUTE_CADDY_CONVERGE;
    assert!(holds_cluster(&s, Method::PUT, &path, body, converge).await);
    let (route, instances) = records().await;
    assert_eq!(route.instance_id, Some(next));
    assert_eq!(instances[1].1.as_deref(), Some("tool.prod"));
}

/// `mail-dev` on a strict member that denies the Router: the install fails before the inbox goes to Caddy, and nobody hears of it.
/// Admitted, it goes live, and nothing opens to the internet.
#[laravel::test(app = router_agent)]
async fn the_fleet_mailpit_waits_until_its_member_admits_the_router(app: Application) {
    use orbit_proto::firewall::exposure::Zone;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    routed_cluster(&s, "direct-shop.orbit").await;
    activate(&s).await;
    make_strict(&s, "mmember").await;
    let rule = deny_on(&s, "mmember", LAN).await;
    let (orders, zone) = (published(&s), zone_answer(&s).await);
    let install = async || {
        let (path, body) = ("/api/v1/nodes/mmember/roles", json!({"role": "mail-dev"}));
        router_operation(&s, Method::POST, path, Some(body), "node.role_add").await
    };
    denied_router(&install().await);
    assert_eq!((published(&s), zone_answer(&s).await), (orders, zone));
    assert!(db::routes::by_domain(INBOX).await.unwrap().is_none());
    assert!(!answers(INBOX).await && !proxies(&s, INBOX));
    assert_eq!(db::held_paths::list().await.unwrap(), []);

    admit(&s, rule).await;
    let op = install().await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let route = db::routes::by_domain(INBOX).await.unwrap().unwrap();
    assert_eq!((&*route.status, &*route.publication), ("active", "private"));
    assert!(answers(INBOX).await && proxies(&s, INBOX));
    orbit_hub_core::firewall::exposures::refresh(&s).await;
    let agent = s.bus.agent().unwrap();
    let held = agent.firewall("mmember", |f| f.held.clone()).unwrap();
    assert!(held.exposures.iter().all(|e| e.zone != Zone::Wan));
}

/// `node`, with legacy access, can be switched.
async fn make_switchable(s: &TestState, node: &str) {
    use orbit_hub_core::firewall::{exposures::refresh, fake};
    use orbit_proto::firewall::exposure::Access;

    make_strict(s, node).await;
    fake::make_switchable(s, node).await;
    let back = orbit_hub_core::firewall::snapshot::switch::start(s, node, Access::Legacy).await;
    let back = back.unwrap().expect("it was strict").id;
    let done = crate::api::tests::finished(s, &back.to_string()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(s).await;
}

/// The one private Route of an Instance without attachments moves to a member behind the Router, while that member is about to get strict
/// access. An operator denies the Router there: the source goes on serving and the destination gets no site. Without that it moves.
#[laravel::test(app = router_agent)]
async fn a_private_route_moves_only_where_its_router_gets_in(app: Application) {
    use orbit_hub_core::firewall::fake::{queue_strict, until_waiting};
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    routed_dev_nodes(&s).await;
    web_project(&s).await;
    let body =
        json!({"project": "shop", "node": "source", "name": "default", "domain": "shop.orbit"});
    let path = "/api/v1/instances";
    let op = router_operation(&s, Method::POST, path, Some(body), "instance.create").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let id = op["input"]["instance_id"].as_i64().unwrap();
    make_switchable(&s, "destination").await;
    let agent = s.bus.agent().unwrap();
    let sent = |node: &str, kind: &str| {
        let runs = agent.runs().into_iter();
        runs.filter(|run| run.node == node && run.kind == kind)
            .count()
    };
    let transfer = async || {
        let switch = queue_strict(&s, "destination").await;
        let hub = s.clone();
        let moved = laravel::task::spawn(async move {
            let path = format!("/api/v1/instances/{id}/transfer");
            let body = Some(json!({"node": "destination"}));
            router_operation(&hub, Method::POST, &path, body, "instance.transfer").await
        });
        until_waiting(1).await;
        let switched = switch.ends(&s).await;
        assert_eq!(switched.status, db::Status::Succeeded, "{switched:?}");
        moved.await.unwrap()
    };
    let owner = async || db::routes::for_instance(id).await.unwrap().remove(0).node;

    let rule = deny_on(&s, "destination", WIREGUARD).await;
    let op = transfer().await;
    assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
    let error = op["error"].as_str().unwrap();
    assert!(error.contains("denies 443/tcp to 10.44.0.10"), "{error}");
    assert_eq!(owner().await, "source");
    assert_eq!(sent("source", action::INSTANCE_TRANSFER_EXPORT), 0);
    assert_eq!(sent("destination", action::INSTANCE_TRANSFER_IMPORT), 0);
    assert_eq!(sent("destination", action::ROUTE_CADDY_CONVERGE), 0);

    admit(&s, rule).await;
    use orbit_proto::firewall::exposure::Access;
    let back = orbit_hub_core::firewall::snapshot::switch::start(&s, "destination", Access::Legacy);
    let back = back.await.unwrap().unwrap().id;
    crate::api::tests::finished(&s, &back.to_string()).await;
    let op = transfer().await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(owner().await, "destination");
    assert!(sent("destination", action::ROUTE_CADDY_CONVERGE) > 0);
}

/// How the member's switch comes while the candidate prepares.
#[derive(Clone, Copy, PartialEq)]
enum Switched {
    /// It waits for its turn until the candidate is prepared.
    Queued,
    /// It is over by then.
    Settled,
}

/// The candidate's site takes its new dial with the Router configuration, and a role gives it that way already. The member gets strict
/// access between the first check and that configuration, and may deny the candidate.
///
/// With `direct` the Cluster serves its names directly before, and goes over to Router mode.
async fn a_member_switches_while_the_candidate_prepares(
    app: Application,
    switched: Switched,
    direct: bool,
) {
    use orbit_hub_core::firewall::fake::{queue_strict, until_waiting};
    use orbit_proto::{action, firewall::exposure::Access};

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    db::set_role("joining", "ingress", "active", Utc::now())
        .await
        .unwrap();
    let id = front(&s, "joining", "live.example.test").await;
    if direct {
        without_tld().await;
        let op = mode_set(&s, json!({"mode": "direct"})).await;
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    assert_eq!(dialled(&caddies, "joining", id), BY_NAME);
    make_switchable(&s, "existing").await;
    let agent = s.bus.agent().unwrap();
    let configured = || {
        let runs = agent.runs().into_iter();
        runs.filter(|run| run.node == "joining" && run.kind == action::CLUSTER_CADDY_CONFIGURE)
            .count()
    };
    for denies in [true, false] {
        let before = configured();
        let dials_before = caddies.dials("joining", id).len();
        let rule = match denies {
            true => Some(deny(&s, "192.168.6.12").await),
            false => None,
        };
        agent.hold_kind(action::CLUSTER_ROUTER_PREPARE);
        let hub = s.clone();
        let set = laravel::task::spawn(async move {
            if direct {
                let body = json!({"mode": "router", "router": "joining"});
                return mode_set(&hub, body).await;
            }
            let path = "/api/v1/clusters/1/router/joining";
            router_operation(&hub, Method::PUT, path, None, "cluster.router_set").await
        });
        agent.wait_for_held_receipt().await;
        let mut switch = Some(queue_strict(&s, "existing").await);
        if switched == Switched::Settled {
            let done = switch.take().unwrap().ends(&s).await;
            assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
        }
        agent.hold(false);
        s.bus.release_held();
        if let Some(switch) = switch {
            until_waiting(1).await;
            assert_eq!(configured(), before, "the candidate waits for the switch");
            let done = switch.ends(&s).await;
            assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
        }
        let op = set.await.unwrap();
        if let Some(rule) = rule {
            assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
            assert_eq!(dialled(&caddies, "joining", id), BY_NAME);
            let dials = caddies.dials("joining", id).split_off(dials_before);
            assert!(
                !dials.iter().flatten().any(|dial| dial == OVER_LAN),
                "{dials:?}"
            );
            let cluster = clusters::get(1).await.unwrap().unwrap();
            let former = (!direct).then_some("router");
            assert_eq!(cluster.active_router(), former);
            admit(&s, rule).await;
            let back =
                orbit_hub_core::firewall::snapshot::switch::start(&s, "existing", Access::Legacy);
            let back = back.await.unwrap().unwrap().id;
            crate::api::tests::finished(&s, &back.to_string()).await;
            continue;
        }
        assert_eq!(op["status"], "succeeded", "{op}");
        assert_eq!(dialled(&caddies, "joining", id), OVER_LAN);
    }
}

#[laravel::test(app = router_agent)]
async fn a_router_candidate_waits_for_a_switch_that_is_queued_while_it_prepares(app: Application) {
    a_member_switches_while_the_candidate_prepares(app, Switched::Queued, false).await;
}

#[laravel::test(app = router_agent)]
async fn a_router_candidate_is_judged_by_a_switch_that_ended_while_it_prepared(app: Application) {
    a_member_switches_while_the_candidate_prepares(app, Switched::Settled, false).await;
}

#[laravel::test(app = router_agent)]
async fn a_new_router_of_a_direct_cluster_waits_for_a_switch_while_it_prepares(app: Application) {
    a_member_switches_while_the_candidate_prepares(app, Switched::Queued, true).await;
}

#[laravel::test(app = router_agent)]
async fn a_new_router_of_a_direct_cluster_is_judged_by_a_switch_that_ended(app: Application) {
    a_member_switches_while_the_candidate_prepares(app, Switched::Settled, true).await;
}

/// A private Route moves to a member that is about to get strict access, and somebody creates another private Route there meanwhile. That
/// one needs the Cluster as the move does, and the member's firewall: it lets go of the Cluster while it waits for the switch. The move
/// ends first, then the switch, and an operator's deny for the Router refuses the new Route without a site.
#[laravel::test(app = router_agent)]
async fn a_private_route_waits_for_a_switch_without_the_cluster_that_a_move_needs(
    app: Application,
) {
    use orbit_hub_core::firewall::fake::{queue_strict, until_waiting};
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    routed_dev_nodes(&s).await;
    web_project(&s).await;
    let body =
        json!({"project": "shop", "node": "source", "name": "default", "domain": "shop.orbit"});
    let path = "/api/v1/instances";
    let op = router_operation(&s, Method::POST, path, Some(body), "instance.create").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let id = op["input"]["instance_id"].as_i64().unwrap();
    make_switchable(&s, "destination").await;
    let agent = s.bus.agent().unwrap();
    let sites = || {
        let runs = agent.runs().into_iter();
        let sent = runs
            .filter(|run| run.node == "destination" && run.kind == action::ROUTE_CADDY_CONVERGE);
        sent.map(|run| run.params["sites"].to_string())
            .collect::<String>()
    };
    agent.hold_kind(action::INSTANCE_TRANSFER_IMPORT);
    let hub = s.clone();
    let moved = laravel::task::spawn(async move {
        let path = format!("/api/v1/instances/{id}/transfer");
        let body = Some(json!({"node": "destination"}));
        router_operation(&hub, Method::POST, &path, body, "instance.transfer").await
    });
    agent.wait_for_held_receipt().await;
    deny_on(&s, "destination", WIREGUARD).await;
    let switch = queue_strict(&s, "destination").await;
    let hub = s.clone();
    let second = laravel::task::spawn(async move {
        let body = Some(route_body("destination", "second.orbit"));
        router_operation(&hub, Method::POST, "/api/v1/routes", body, "route.create").await
    });
    until_waiting(1).await;
    agent.hold(false);
    s.bus.release_held();

    let op = moved.await.unwrap();
    assert_eq!(op["status"], "succeeded", "{op}");
    assert!(!switch.began() && !second.is_finished());
    assert!(sites().contains("shop.orbit") && !sites().contains("second.orbit"));
    let done = switch.ends(&s).await;
    assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
    let op = second.await.unwrap();
    assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
    let error = op["error"].as_str().unwrap();
    assert!(error.contains("denies 443/tcp to 10.44.0.10"), "{error}");
    assert!(!sites().contains("second.orbit"));
}

/// The relocation of an app role moves Instances with their private Routes, and needs the Cluster while a switch to strict access waits for it.
/// A node that joins that Cluster would keep it and wait for the switch. It owns only itself and the Router, so it is refused for the
/// relocation of another member's apps, to it or from it.
#[laravel::test(app = router_agent)]
async fn no_node_joins_a_cluster_beside_the_relocation_of_a_members_apps(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    live_cluster(&s).await;
    for (to, from) in [("existing", "fresh"), ("fresh", "existing")] {
        let input = json!({"role": "app-prod", "from": from});
        let kind = orbit_hub_core::operations::kinds::ROLE_RELOCATE;
        let relocation = crate::operations::record(to, kind, input).await.unwrap();
        let (status, res) = call(&s, Method::PUT, JOINING_MEMBER, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "cluster.router_busy", "{res}");
        let over =
            "UPDATE operations SET status = 'succeeded', finished_at = created_at WHERE id = ?1";
        let query = db::sql(over).unwrap().bind(relocation.id.to_string());
        query.statement().await.unwrap();
        s.locks.release(relocation.id);
    }
    let op = router_operation(&s, Method::PUT, JOINING_MEMBER, None, "cluster.node_add").await;
    assert_eq!(op["status"], "succeeded", "{op}");
}

/// When the member's switch comes to nothing.
#[derive(Clone, Copy, PartialEq)]
enum Reverted {
    /// While the recovery of the Router waits for it.
    Meanwhile,
    /// Between the detach that the Router missed and its recovery: the Hub that waited was stopped.
    Before,
}

/// A Router missed the end of a detach and keeps the proxy that its own site works by. The recovery at a Hub start runs outside of an
/// Operation. The backend's switch to strict access comes to nothing, and its operator denies the address that the site would dial without
/// that proxy. The Router keeps it, and what it owes. Once the way is open the recovery goes through. With `beside` another site of the
/// Router leads to a strict node, so the recovery goes on as an Operation after the wait.
async fn a_recovery_outlives_a_reverted_switch(app: Application, reverted: Reverted, beside: bool) {
    use orbit_hub_core::firewall::fake::queue_strict;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    if beside {
        public_site(&s, "router", "beside.example.test", "https://joining.prod").await;
        make_strict(&s, "joining").await;
    }
    make_switchable(&s, "existing").await;
    let agent = s.bus.agent().unwrap();
    detached_behind_the_router(&s, &refuses, &[]).await;
    agent.firewall("existing", |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"));
    });
    let sent = || configurations(&agent.runs(), "router").len();
    let before = sent();
    let recovers = async || {
        let recovery = {
            let s = s.clone();
            async move { restart(&s).await }
        };
        let switch = queue_strict(&s, "existing").await;
        let mut recovery = Some(recovery);
        let mut running = None;
        if reverted == Reverted::Meanwhile {
            running = recovery.take().map(laravel::task::spawn);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            assert_eq!(sent(), before, "it waits for the switch");
        }
        let done = switch.ends(&s).await;
        assert_eq!(done.status, db::Status::Failed, "{done:?}");
        match (running, recovery) {
            (Some(running), _) => running.await.unwrap(),
            (None, Some(recovery)) => recovery.await,
            (None, None) => unreachable!(),
        }
        // One that had to become an Operation runs on its own.
        for _ in 0..200 {
            let open = "SELECT COUNT(*) FROM operations WHERE finished_at IS NULL";
            let open = db::sql(open).unwrap().scalar::<i64>().await.unwrap();
            if open == Some(0) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the recovery is still open");
    };
    let rule = deny(&s, WIREGUARD).await;
    recovers().await;
    assert_eq!(sent(), before, "nothing replaces what the Router has");
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    assert_eq!(pending().await, ["router"]);

    admit(&s, rule).await;
    recovers().await;
    assert!(sent() > before);
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert!(pending().await.is_empty());
}

#[laravel::test(app = router_agent)]
async fn a_recovery_that_waited_is_judged_by_a_reverted_switch(app: Application) {
    a_recovery_outlives_a_reverted_switch(app, Reverted::Meanwhile, false).await;
}

#[laravel::test(app = router_agent)]
async fn a_recovery_that_goes_on_as_an_operation_is_judged_by_a_reverted_switch(app: Application) {
    a_recovery_outlives_a_reverted_switch(app, Reverted::Meanwhile, true).await;
}

#[laravel::test(app = router_agent)]
async fn a_recovery_is_judged_by_a_switch_that_was_reverted_before_the_hub_started(
    app: Application,
) {
    a_recovery_outlives_a_reverted_switch(app, Reverted::Before, false).await;
}

/// A change that gives a node a new proxy to a member.
#[derive(Clone, Copy, PartialEq)]
enum Proxied {
    /// Another member becomes the Router of the Cluster, which one of its own serves by now.
    AnotherRouter,
    /// A Cluster that serves its names directly gets one.
    FirstRouter,
    /// The member joins the Router.
    JoiningMember,
}

/// Nobody but the Cluster's Router proxies to the members, and only for their own private sites. The member that it is about to dial is
/// about to get strict access: no proxy is there before that is over, or after its operator's deny, and what served goes on. Then it
/// comes. The switch comes to nothing first, and the deny counts as well.
async fn the_proxies_of_a_router_wait_for_a_switch(app: Application, change: Proxied) {
    use orbit_hub_core::firewall::fake::{queue_strict, until_waiting};
    use orbit_proto::{action, firewall::exposure::Access};

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    let (router, member, domain, from) = match change {
        Proxied::JoiningMember => ("router", "joining", "joining.orbit", LAN),
        _ => ("joining", "existing", "existing.prod", "192.168.6.12"),
    };
    if change == Proxied::JoiningMember {
        live_cluster(&s).await;
        private_route(&s, member, domain).await;
    } else {
        two_owner_cluster(&s).await;
    }
    if change == Proxied::FirstRouter {
        without_tld().await;
        let op = mode_set(&s, json!({"mode": "direct"})).await;
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    make_switchable(&s, member).await;
    let agent = s.bus.agent().unwrap();
    let proxies = || {
        let sent = configurations(&agent.runs(), router).into_iter();
        let proxies = sent.filter(|(_, config)| config["proxies"].to_string().contains(domain));
        proxies.count()
    };
    let request = || {
        let hub = s.clone();
        laravel::task::spawn(async move {
            let set = "/api/v1/clusters/1/router/joining";
            match change {
                Proxied::AnotherRouter => {
                    router_operation(&hub, Method::PUT, set, None, "cluster.router_set").await
                }
                Proxied::FirstRouter => {
                    mode_set(&hub, json!({"mode": "router", "router": "joining"})).await
                }
                Proxied::JoiningMember => {
                    let kind = "cluster.node_add";
                    router_operation(&hub, Method::PUT, JOINING_MEMBER, None, kind).await
                }
            }
        })
    };
    let selected = async || {
        let cluster = clusters::get(1).await.unwrap().unwrap();
        (
            cluster.active_router().map(str::to_owned),
            cluster.nodes.contains(&member.to_owned()),
        )
    };
    let served = selected().await;
    let rule = deny_on(&s, member, from).await;
    for (denies, reverts) in [(true, true), (true, false), (false, false)] {
        if !denies {
            admit(&s, rule).await;
        }
        agent.firewall(member, |f| {
            f.reverts = reverts.then_some(("firewall.unconfirmed", "no answer"));
        });
        let before = proxies();
        // A candidate can be prepared by the time that somebody asks for the switch.
        let prepares = change != Proxied::JoiningMember;
        let (switch, changed) = if prepares {
            agent.hold_kind(action::CLUSTER_ROUTER_PREPARE);
            let changed = request();
            agent.wait_for_held_receipt().await;
            let switch = queue_strict(&s, member).await;
            agent.hold(false);
            s.bus.release_held();
            (switch, changed)
        } else {
            (queue_strict(&s, member).await, request())
        };
        until_waiting(1).await;
        assert_eq!(proxies(), before, "no proxy before the switch is over");
        let done = switch.ends(&s).await.status;
        assert_eq!(done == db::Status::Failed, reverts);
        let op = changed.await.unwrap();
        if !denies {
            assert_eq!(op["status"], "succeeded", "{op}");
            assert!(proxies() > before);
            continue;
        }
        assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
        assert_eq!(proxies(), before);
        assert_eq!(selected().await, served);
        if !reverts {
            let back =
                orbit_hub_core::firewall::snapshot::switch::start(&s, member, Access::Legacy);
            let back = back.await.unwrap().unwrap().id;
            crate::api::tests::finished(&s, &back.to_string()).await;
        }
    }
}

#[laravel::test(app = router_agent)]
async fn another_router_gets_its_proxies_after_the_switch_of_a_member(app: Application) {
    the_proxies_of_a_router_wait_for_a_switch(app, Proxied::AnotherRouter).await;
}

#[laravel::test(app = router_agent)]
async fn the_first_router_gets_its_proxies_after_the_switch_of_a_member(app: Application) {
    the_proxies_of_a_router_wait_for_a_switch(app, Proxied::FirstRouter).await;
}

#[laravel::test(app = router_agent)]
async fn a_router_gets_the_proxy_to_a_joining_member_after_its_switch(app: Application) {
    the_proxies_of_a_router_wait_for_a_switch(app, Proxied::JoiningMember).await;
}

/// `node` gets another LAN address, or loses its own, and the Router dials a member at another address then. That member is about to get
/// strict access. The Router keeps the proxy that it has until that is over, and its probe says then that the member does not let it in: it
/// keeps the proxy after that, too. The same request again changes it.
async fn a_lan_change_waits_for_the_switch_of_a_member(
    app: Application,
    node: &'static str,
    lan: Option<&'static str>,
    upstream: &'static str,
) {
    use orbit_hub_core::firewall::fake::queue_strict;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    router_lan_cluster(&s).await;
    make_switchable(&s, "existing").await;
    let refused = app.resolve::<RefusedUpstream>().await;
    let agent = s.bus.agent().unwrap();
    let sent = || configurations(&agent.runs(), "router").len();
    let before = sent();
    let switch = queue_strict(&s, "existing").await;
    let hub = s.clone();
    let patched =
        laravel::task::spawn(async move { patch_node(&hub, node, json!({"lan_ip": lan})).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(sent(), before, "it waits for the switch");
    assert!(!patched.is_finished());
    refused.set(upstream);
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let (status, reply) = patched.await.unwrap();
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(reply["error"]["code"], "cluster.member_refresh_failed");
    assert_eq!(sent(), before, "the Router keeps the proxy that it has");

    let (status, reply) = patch_node(&s, node, json!({"lan_ip": lan})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let config = last_config(&s, "router");
    assert_eq!(super::upstream(&config, "existing.prod"), upstream);
}

#[laravel::test(app = router_agent)]
async fn a_router_without_its_lan_address_waits_for_the_switch_of_a_member(app: Application) {
    a_lan_change_waits_for_the_switch_of_a_member(app, "router", None, "10.44.0.11:443").await;
}

#[laravel::test(app = router_agent)]
async fn a_member_without_its_lan_address_waits_for_its_own_switch(app: Application) {
    a_lan_change_waits_for_the_switch_of_a_member(app, "existing", None, "10.44.0.11:443").await;
}
