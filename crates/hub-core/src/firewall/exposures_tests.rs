use std::sync::Arc;

use chrono::Utc;
use laravel::Application;
use orbit_proto::firewall::exposure::Access;
use serde_json::json;

use super::*;
use crate::bus::{Bus, fake::Agent};
use crate::db::clusters::{Fields, State};
use crate::db::databases::{self as ddb, NewDatabase};
use crate::firewall::fake;
use crate::presence;
use crate::testing::{SERVING_IP, SERVING_NODE, TestState, instance_on, record_serving};

fn app() -> Application {
    crate::testing::testing_with(|state| {
        let agent = Agent::new(|_, _| Ok(json!({})));
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
        state.serving_node = Some(SERVING_NODE.into());
    })
}

/// A node at `10.44.0.<last>` on WireGuard, with these roles.
async fn node(name: &str, last: u8, roles: &[&str]) {
    let settings = orbit_proto::RoleSettings::default();
    let address = format!("10.44.0.{last}");
    let now = Utc::now();
    db::insert_node_with_settings(name, "h", &[], &settings, Some(&address), now)
        .await
        .unwrap();
    for role in roles {
        db::set_role(name, role, "active", now).await.unwrap();
    }
}

async fn lan(name: &str, last: u8) {
    db::node_settings::set_lan_ip(name, Some([192, 168, 6, last].into()))
        .await
        .unwrap();
}

async fn derived(state: &AppState, name: &str) -> Derived {
    let records = Records::load(state, None).await.unwrap();
    records.derive(records.node(name).unwrap())
}

/// Who may use each exposure of `name`: its consumers, or `any`.
async fn open(state: &AppState, name: &str) -> BTreeMap<String, String> {
    let derived = derived(state, name).await;
    // Whatever is derived is something a strict table takes.
    let sets = derived.source_sets();
    for exposure in derived.exposures() {
        assert!(orbit_proto::is_process_name(&exposure.name), "{exposure:?}");
        if let Source::Set(set) = &exposure.source {
            assert!(!sets[set].is_empty(), "{exposure:?}");
        }
    }
    derived
        .exposures
        .into_iter()
        .map(|declared| {
            let who = declared.consumers.map_or("any".to_owned(), |nodes| {
                nodes.into_keys().collect::<Vec<_>>().join(",")
            });
            (declared.exposure.name, who)
        })
        .collect()
}

fn only(open: BTreeMap<String, String>, service: &str) -> Vec<(String, String)> {
    let ours = open
        .into_iter()
        .filter(|(name, _)| name.starts_with(service));
    ours.collect()
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    let owned = expected.iter().map(|(a, b)| ((*a).into(), (*b).into()));
    owned.collect()
}

/// An active PostgreSQL server on `node`, with one database.
async fn database(node: &str, port: i64, address: &str, lan: Option<&str>) -> i64 {
    let now = Utc::now();
    let slug = format!("pg-{node}-{port}");
    let server = ddb::upsert_server(&slug, "pgsql", node, "18", port, now)
        .await
        .unwrap()
        .unwrap();
    ddb::set_server_bindings(server, address, Some("10.253.0.1"), lan, now)
        .await
        .unwrap();
    let new = NewDatabase {
        slug: &format!("db-{node}-{port}"),
        driver: "pgsql",
        server_id: server,
        database: "app",
        locale: None,
        username: "app",
        password: "synthetic",
        acl_rules: None,
    };
    let id = ddb::insert_database(&new, now).await.unwrap().unwrap();
    ddb::set_database_status(id, "active", now).await.unwrap();
    id
}

async fn works_on(instance: i64, worker: &str) {
    sql("UPDATE instances SET worker_node = (SELECT id FROM nodes WHERE name = ?2) WHERE id = ?1")
        .unwrap()
        .bind(instance)
        .bind(worker)
        .statement()
        .await
        .unwrap();
}

/// A Docker Process of the node itself that publishes `ports`.
async fn process(node: &str, name: &str, ports: &[&str]) -> i64 {
    let spec = json!({"image": "example.test/app:1", "ports": ports});
    let new = db::processes::NewProcess {
        node: node.into(),
        instance_id: None,
        project_process_id: None,
        name: name.into(),
        runtime: "docker".into(),
        spec: spec.as_object().unwrap().clone(),
        desired_state: "running".into(),
    };
    let process = db::processes::insert_process(&new, Utc::now()).await;
    process.unwrap().id
}

async fn route(domain: &str, node: &str, publication: &str, upstream: Option<&str>) -> i64 {
    let new = db::routes::NewRoute {
        domain: domain.into(),
        publication: publication.into(),
        node: node.into(),
        instance_id: None,
        web_root: None,
        upstream: upstream.map(str::to_owned),
    };
    let id = db::routes::insert(&new, Utc::now()).await.unwrap();
    id.unwrap()
}

#[laravel::test(app = app)]
async fn admins_are_the_hub_and_the_nodes_with_a_grant_to_it(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    for (name, last) in [("target", 10), ("laptop", 11), ("friend", 12)] {
        node(name, last, &[]).await;
    }
    let now = Utc::now();
    db::access::add_grant("laptop", SERVING_NODE, now)
        .await
        .unwrap();
    // A grant to one node makes nobody an administrator, not even there.
    db::access::add_grant("friend", "target", now)
        .await
        .unwrap();
    let admin = derived(&state, "target")
        .await
        .source_sets()
        .remove(ADMIN_SET);
    let expected: [IpAddr; 2] = [SERVING_IP.into(), [10, 44, 0, 11].into()];
    assert_eq!(admin.unwrap(), BTreeSet::from(expected));
    db::access::remove_grant("laptop", SERVING_NODE)
        .await
        .unwrap();
    assert_eq!(derived(&state, "target").await.admin.len(), 1);
}

#[laravel::test(app = app)]
async fn web_ports_are_public_only_on_ingress_and_nodes_with_a_direct_public_route(
    app: Application,
) {
    let state = crate::testing::state(&app).await;
    node("edge", 10, &["ingress"]).await;
    node("prod", 11, &["app-prod"]).await;
    node("dev", 12, &["app-dev"]).await;
    node("bare", 13, &["database"]).await;
    let wan = async |name: &str| {
        let open = open(&state, name).await;
        let mut wan = open.into_iter().filter(|(n, _)| n.ends_with("-wan"));
        wan.all(|(_, who)| who == "any").then_some(()).unwrap();
        self::open(&state, name)
            .await
            .keys()
            .filter(|n| n.ends_with("-wan"))
            .count()
    };
    assert_eq!(wan("edge").await, 3);
    for private in ["prod", "dev", "bare"] {
        assert_eq!(wan(private).await, 0, "{private}");
    }
    let everywhere = pairs(&[
        ("web-443-tcp-incus", "any"),
        ("web-443-tcp-wireguard", "any"),
        ("web-443-udp-incus", "any"),
        ("web-443-udp-wireguard", "any"),
        ("web-80-tcp-incus", "any"),
        ("web-80-tcp-wireguard", "any"),
    ]);
    assert_eq!(only(open(&state, "prod").await, "web"), everywhere);
    assert_eq!(only(open(&state, "bare").await, "web"), []);

    // A public Route on the ingress node that ends on `prod` leaves `prod` private; one on `prod` itself does not.
    route(
        "a.example.test",
        "edge",
        "public",
        Some("https://prod.example.test"),
    )
    .await;
    route("b.example.test", "dev", "private", None).await;
    assert_eq!((wan("prod").await, wan("dev").await), (0, 0));
    let direct = route("c.example.test", "prod", "public", None).await;
    assert_eq!(wan("prod").await, 3);
    db::routes::set_status(direct, "failed", Utc::now())
        .await
        .unwrap();
    assert_eq!(wan("prod").await, 0);
}

#[laravel::test(app = app)]
async fn the_lan_reaches_web_ports_from_the_router_and_ingress_nodes_alone(app: Application) {
    let state = crate::testing::state(&app).await;
    for (name, last, roles) in [
        ("member", 10, &["app-prod"] as &[_]),
        ("router", 11, &["app-dev"]),
        ("edge", 12, &["ingress"]),
        ("other", 13, &["app-dev"]),
    ] {
        node(name, last, roles).await;
        lan(name, last).await;
    }
    node("far-edge", 14, &["ingress"]).await;
    let now = Utc::now();
    let fields = Fields {
        name: "home".into(),
        tld: Some("home".into()),
    };
    let cluster = db::clusters::insert(&fields, now).await.unwrap();
    for member in ["member", "router", "other"] {
        db::clusters::add_member(cluster, member, now)
            .await
            .unwrap();
    }
    db::clusters::set_router(
        cluster,
        Some("router"),
        Some("active"),
        None,
        State::Active,
        now,
    )
    .await
    .unwrap();
    let web = only(open(&state, "member").await, "web");
    let from_lan: Vec<_> = web
        .into_iter()
        .filter(|(n, _)| n.ends_with("-lan"))
        .collect();
    let expected = [
        ("web-443-tcp-lan", "edge,router"),
        ("web-443-udp-lan", "edge,router"),
        ("web-80-tcp-lan", "edge,router"),
    ];
    assert_eq!(from_lan, pairs(&expected));
    let derived = derived(&state, "member").await;
    let exposure = derived
        .exposures()
        .into_iter()
        .find(|e| e.name == "web-443-tcp-lan")
        .unwrap();
    let own = Destination::Address([192, 168, 6, 10].into());
    assert_eq!(exposure.destination, own);
    let router: IpAddr = [192, 168, 6, 11].into();
    let Source::Set(set) = exposure.source else {
        panic!("everyone on the LAN")
    };
    assert!(derived.source_sets()[&set].contains(&router));
}

#[laravel::test(app = app)]
async fn dns_broker_and_bus_answer_on_the_node_with_the_role(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    node("names", 10, &["dns"]).await;
    node("broker", 11, &["nats"]).await;
    node("bus", 12, &["bus"]).await;
    node("plain", 13, &[]).await;
    let dns = [
        ("dns-53-tcp-wireguard", "any"),
        ("dns-53-udp-wireguard", "any"),
    ];
    assert_eq!(only(open(&state, "names").await, "dns"), pairs(&dns));
    let broker = [("broker-4222-tcp-wireguard", "any")];
    assert_eq!(only(open(&state, "broker").await, "broker"), pairs(&broker));
    let bus = [("bus-4470-udp-wireguard", "any")];
    assert_eq!(only(open(&state, "bus").await, "bus"), pairs(&bus));
    assert_eq!(open(&state, "plain").await, BTreeMap::new());

    // The Hub's own host has the broker only while no other node owns it.
    let hub = async |state: &AppState| only(open(state, SERVING_NODE).await, "broker");
    assert_eq!(hub(&state).await, pairs(&broker));
    let mut moved = AppState::clone(&state);
    let stored = "nats://10.44.0.11:4222";
    let owner = db::broker::BrokerOwner::External;
    let settings = db::broker::BrokerSettings::new(owner, stored, stored).unwrap();
    let effective = crate::state::EffectiveBroker::from_stored(&settings);
    moved.firewall_ports = HubPorts::for_broker("127.0.0.1:8080", &effective, None, 51820).unwrap();
    assert_eq!(hub(&moved).await, []);
}

#[laravel::test(app = app)]
async fn a_database_server_admits_the_nodes_of_its_instances_on_the_attached_network(
    app: Application,
) {
    let state = crate::testing::state(&app).await;
    for (name, last) in [
        ("data", 10),
        ("dev", 11),
        ("worker", 12),
        ("near", 13),
        ("other", 14),
    ] {
        node(name, last, &["app-dev"]).await;
        lan(name, last).await;
    }
    let shared = database("data", 5432, "10.44.0.10", Some("192.168.6.10")).await;
    let unused = database("data", 5433, "10.44.0.10", None).await;
    assert_ne!(shared, unused);
    let split = instance_on("dev", "split", "laravel-app", "active").await;
    works_on(split, "worker").await;
    let near = instance_on("near", "near", "laravel-app", "active").await;
    let own = instance_on("data", "own", "laravel-app", "active").await;
    instance_on("other", "none", "laravel-app", "active").await;
    let now = Utc::now();
    ddb::set_target(split, "DB", shared, now).await.unwrap();
    // The server's own node reaches it over the Instance bridge.
    ddb::set_target(own, "DB", shared, now).await.unwrap();
    let over_lan = ddb::Network::Lan;
    ddb::set_target_network(near, "DB", shared, over_lan, now)
        .await
        .unwrap();
    let expected = [
        ("database-5432-tcp-lan-docker", "near"),
        ("database-5432-tcp-wireguard-docker", "dev,worker"),
    ];
    let databases = async || only(open(&state, "data").await, "database");
    assert_eq!(databases().await, pairs(&expected));

    // One prefix gone leaves the other's path; the last one gone closes it.
    ddb::set_target(split, "REPORTS", shared, now)
        .await
        .unwrap();
    ddb::delete_target(split, "DB", shared).await.unwrap();
    assert_eq!(databases().await, pairs(&expected));
    ddb::delete_target(split, "REPORTS", shared).await.unwrap();
    assert_eq!(databases().await, pairs(&expected[..1]));
}

#[laravel::test(app = app)]
async fn a_node_process_admits_attached_instances_and_routes_that_proxy_to_it(app: Application) {
    let state = crate::testing::state(&app).await;
    for (name, last) in [("services", 10), ("dev", 11), ("edge", 12), ("other", 13)] {
        node(name, last, &["app-dev"]).await;
    }
    let search = process("services", "search", &["10.44.0.10:7700:7700"]).await;
    process(
        "services",
        "panel",
        &["10.44.0.10:3000:80", "127.0.0.1:3001:81"],
    )
    .await;
    let instance = instance_on("dev", "shop", "laravel-app", "active").await;
    let target = db::node_services::Target {
        id: 0,
        instance_id: instance,
        process_id: search,
        node: "services".into(),
        address: [10, 44, 0, 10].into(),
        port: 7700,
        host_env_key: "SEARCH_HOST".into(),
        port_env_key: "SEARCH_PORT".into(),
    };
    let target = db::node_services::insert(&target).await.unwrap();
    route(
        "panel.example.test",
        "edge",
        "private",
        Some("http://10.44.0.10:3000"),
    )
    .await;
    // Neither a port that no Process publishes there nor one on loopback is a Process's.
    for (domain, port) in [("a.example.test", 22), ("b.example.test", 3001)] {
        let upstream = format!("http://10.44.0.10:{port}");
        route(domain, "other", "private", Some(&upstream)).await;
    }
    let expected = [
        ("process-3000-tcp-wireguard-docker", "edge"),
        ("process-7700-tcp-wireguard-docker", "dev"),
    ];
    let open = async || only(open(&state, "services").await, "process");
    assert_eq!(open().await, pairs(&expected));
    db::node_services::delete(instance, target.id)
        .await
        .unwrap();
    assert_eq!(open().await, pairs(&expected[..1]));
}

#[laravel::test(app = app)]
async fn mailpit_admits_the_development_nodes(app: Application) {
    let state = crate::testing::state(&app).await;
    node("mail", 10, &["mail-dev"]).await;
    node("dev", 11, &["app-dev"]).await;
    node("prod", 12, &["app-prod"]).await;
    let mailpit = only(open(&state, "mail").await, "mailpit");
    assert_eq!(mailpit, pairs(&[("mailpit-1025-tcp-wireguard", "dev")]));
    assert_eq!(only(open(&state, "dev").await, "mailpit"), []);
}

#[laravel::test(app = app)]
async fn reverb_admits_the_nodes_whose_instances_use_that_listener(app: Application) {
    let state = crate::testing::state(&app).await;
    for (name, last, roles) in [
        ("aws", 10, &["websocket"] as &[_]),
        ("live", 11, &["websocket"]),
        ("dev", 12, &[]),
        ("other", 13, &[]),
        ("spare", 14, &[]),
    ] {
        node(name, last, roles).await;
    }
    let now = Utc::now();
    for (node, last) in [("aws", 10), ("live", 11)] {
        let listener = NodeRecord {
            node: node.into(),
            epoch: "e".into(),
            revision: 1,
            address: format!("10.44.0.{last}"),
            bridge_address: None,
            applied_at: now,
        };
        db::websockets::record_node(&listener).await.unwrap();
    }
    let app_row = "INSERT INTO websocket_apps (id, name, app_id, key, secret, credential_generation, created_at, revision)
                   VALUES (1, 'chat', '1', 'k', ?1, 1, ?2, 1)";
    let secret = db::encrypt("synthetic".to_owned()).await.unwrap();
    let query = sql(app_row).unwrap().bind(&secret).bind(db::ts(now));
    query.statement().await.unwrap();
    let mut instances = BTreeMap::new();
    for node in ["dev", "live", "other"] {
        let instance = instance_on(node, node, "laravel-app", "active").await;
        instances.insert(node, instance);
    }
    for node in ["dev", "live"] {
        db::websockets::set_target(instances[node], 1, now)
            .await
            .unwrap();
    }
    // `live` has its own listener, and `dev` takes the first one.
    let to = |node: &str| pairs(&[("reverb-8443-tcp-wireguard", node)]);
    let reverb = async |node: &str| only(open(&state, node).await, "reverb");
    assert_eq!(reverb("aws").await, to("dev"));
    assert_eq!(reverb("live").await, []);

    // The role of `aws` cannot be removed, so Reverb may still run. An Instance that was given it keeps it. One that comes
    // later picks the other listener and never had this one, whatever their order.
    let web = db::websockets::Side::Web;
    db::websockets::bind(instances["dev"], web, Some("aws"))
        .await
        .unwrap();
    let host = "UPDATE nodes SET host = '10.44.0.10' WHERE name = 'aws'";
    sql(host).unwrap().statement().await.unwrap();
    db::set_role("aws", "websocket", "removing", now)
        .await
        .unwrap();
    assert_eq!(reverb("aws").await, to("dev"));
    db::fail_role_removal("aws", "websocket", now)
        .await
        .unwrap();
    db::websockets::set_target(instances["other"], 1, now)
        .await
        .unwrap();
    db::websockets::bind(instances["other"], web, Some("live"))
        .await
        .unwrap();
    assert_eq!(reverb("aws").await, to("dev"));
    assert_eq!(reverb("live").await, to("dev,other"));
    // A worker side counts for its own node.
    let worker = db::websockets::Side::Worker;
    db::instances::set_worker_node(instances["other"], Some("spare"), now)
        .await
        .unwrap();
    db::websockets::bind(instances["other"], worker, Some("aws"))
        .await
        .unwrap();
    assert_eq!(reverb("aws").await, to("dev,spare"));
    db::websockets::delete_target(instances["other"], 1)
        .await
        .unwrap();
    assert_eq!(reverb("aws").await, to("dev"));
    // Its last Instance got the other listener.
    db::websockets::bind(instances["dev"], web, Some("live"))
        .await
        .unwrap();
    assert_eq!(reverb("aws").await, []);
    assert_eq!(reverb("live").await, to("dev"));

    // One that never answered keeps nobody.
    db::delete_role("aws", "websocket").await.unwrap();
    db::set_role("aws", "websocket", "pending", now)
        .await
        .unwrap();
    db::websockets::bind(instances["dev"], web, Some("aws"))
        .await
        .unwrap();
    db::fail_role_add("aws", "websocket", now).await.unwrap();
    assert_eq!(reverb("aws").await, []);
}

/// One proxy to many ports is one source set, which a node takes. Another consumer of one of them changes that port alone.
#[laravel::test(app = app)]
async fn ports_with_the_same_consumers_share_a_source_set(app: Application) {
    use orbit_firewall::policy::exposure::Strict;

    let state = crate::testing::state(&app).await;
    record_serving().await;
    for (name, last) in [("services", 10), ("edge", 11), ("other", 12)] {
        node(name, last, &[]).await;
    }
    let ports: Vec<u16> = (7001..=7040).collect();
    let bindings: Vec<String> = ports
        .iter()
        .map(|port| format!("10.44.0.10:{port}:80"))
        .collect();
    let bindings: Vec<&str> = bindings.iter().map(String::as_str).collect();
    process("services", "panel", &bindings).await;
    for port in &ports {
        let upstream = format!("http://10.44.0.10:{port}");
        route(
            &format!("p{port}.orbit"),
            "edge",
            "private",
            Some(&upstream),
        )
        .await;
    }
    let edge = IpAddr::from([10, 44, 0, 11]);
    let other = IpAddr::from([10, 44, 0, 12]);
    // The addresses each port admits, as the node that takes the snapshot reads them.
    let admitted = async || {
        let derived = derived(&state, "services").await;
        let strict = Strict {
            source_sets: derived.source_sets(),
            exposures: derived.exposures(),
            ..Strict::default()
        };
        assert_eq!(strict.check(&[]), Ok(()));
        assert!(!strict.source_sets[ADMIN_SET].is_empty());
        let open = strict.exposures.iter().map(|exposure| {
            let Source::Set(set) = &exposure.source else {
                panic!("everyone on {}", exposure.port)
            };
            (exposure.port.get(), strict.source_sets[set].clone())
        });
        (open.collect::<BTreeMap<_, _>>(), strict.source_sets.len())
    };
    let mut expected: BTreeMap<u16, BTreeSet<IpAddr>> = ports
        .iter()
        .map(|port| (*port, BTreeSet::from([edge])))
        .collect();
    assert_eq!(admitted().await, (expected.clone(), 2));

    // The first port, whose name the shared set has.
    route(
        "also.orbit",
        "other",
        "private",
        Some("http://10.44.0.10:7001"),
    )
    .await;
    expected.insert(7001, BTreeSet::from([edge, other]));
    assert_eq!(admitted().await, (expected, 3));
}

/// Two Clusters use the same LAN addresses. An upstream there is the node of the Route's own Cluster, whatever the names.
#[laravel::test(app = app)]
async fn an_upstream_on_a_shared_lan_address_is_in_the_cluster_of_its_route(app: Application) {
    let state = crate::testing::state(&app).await;
    let now = Utc::now();
    for (cluster, proxy, backend, last) in [
        ("one", "proxy-one", "a-backend", 10),
        ("two", "proxy-two", "z-backend", 20),
    ] {
        let fields = Fields {
            name: cluster.into(),
            tld: Some(cluster.into()),
        };
        let cluster = db::clusters::insert(&fields, now).await.unwrap();
        for (name, last, address) in [(proxy, last, 30), (backend, last + 1, 40)] {
            node(name, last, &[]).await;
            lan(name, address).await;
            db::clusters::add_member(cluster, name, now).await.unwrap();
        }
    }
    process("a-backend", "one", &["192.168.6.40:3000:80"]).await;
    node("outside", 30, &[]).await;
    let records = Records::load(&state, None).await.unwrap();
    let to = |route: &str, port: u16| {
        let upstream = format!("http://192.168.6.40:{port}");
        let opened = records.upstream(route, &upstream);
        let unrecorded = records.unrecorded_upstream(route, &upstream);
        let names = |openings: Vec<Opening>| openings.into_iter().map(|o| o.node).collect();
        let (a, b): (Vec<String>, Vec<String>) =
            (names(opened), names(unrecorded.into_iter().collect()));
        (a.join(","), b.join(","))
    };
    let named = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(to("proxy-one", 3000), named("a-backend", ""));
    // Its own Cluster's node publishes nothing, so the Process of the other one is not what answers.
    assert_eq!(to("proxy-two", 3000), named("", "z-backend"));
    assert_eq!(to("proxy-one", 9000), named("", "a-backend"));
    assert_eq!(to("proxy-two", 9000), named("", "z-backend"));
    // From neither LAN the address is no node's, unless a Process says that it is.
    assert_eq!(to("outside", 9000), named("", ""));
    assert_eq!(to("outside", 3000), named("a-backend", ""));
}

/// Two Clusters have a service at the same LAN address and port: a database server in one, a Process in the other.
#[laravel::test(app = app)]
async fn an_endpoint_on_a_shared_lan_address_is_in_the_cluster_of_its_consumer(app: Application) {
    let state = crate::testing::state(&app).await;
    let now = Utc::now();
    for (cluster, consumer, backend, last) in [
        ("one", "dev-one", "a-cache", 10),
        ("two", "dev-two", "z-service", 20),
    ] {
        let fields = Fields {
            name: cluster.into(),
            tld: Some(cluster.into()),
        };
        let cluster = db::clusters::insert(&fields, now).await.unwrap();
        for (name, last, address) in [(consumer, last, 30), (backend, last + 1, 40)] {
            node(name, last, &[]).await;
            lan(name, address).await;
            db::clusters::add_member(cluster, name, now).await.unwrap();
        }
    }
    database("a-cache", 6379, "10.44.0.11", Some("192.168.6.40")).await;
    process("z-service", "service", &["192.168.6.40:6379:80"]).await;
    let records = Records::load(&state, None).await.unwrap();
    let access = json!({"endpoints": [{"address": "192.168.6.40", "port": 6379}]});
    let found = |consumer: &str, known: &[EndpointNode]| {
        let openings = records.endpoints(consumer, &access, known).into_iter();
        openings.map(|o| (o.node, o.service)).collect::<Vec<_>>()
    };
    let at = |node: &str, service: &str| vec![(node.to_owned(), service.to_owned())];
    assert_eq!(found("dev-one", &[]), at("a-cache", "database"));
    assert_eq!(found("dev-two", &[]), at("z-service", "process"));
    // What the attachment itself leads to comes first.
    let known = EndpointNode {
        node: "z-service".into(),
        address: "192.168.6.40".into(),
        port: 6379,
    };
    assert_eq!(found("dev-one", &[known]), at("z-service", "process"));
}

#[laravel::test(app = app)]
async fn conn_server_admits_the_nodes_with_a_grant_to_its_host(app: Application) {
    let state = crate::testing::state(&app).await;
    for (name, last) in [("host", 10), ("laptop", 11), ("other", 12), ("bare", 13)] {
        node(name, last, &[]).await;
    }
    let now = Utc::now();
    let url = "http://10.44.0.10:3773";
    db::conn::upsert_node_env("host", "env-1", "host", url, "synthetic", None, None, now)
        .await
        .unwrap();
    for serving in ["host", "bare"] {
        db::access::add_grant("laptop", serving, now).await.unwrap();
    }
    let both = [
        ("conn-3773-tcp-wireguard", "laptop"),
        ("conn-3773-udp-wireguard", "laptop"),
    ];
    assert_eq!(only(open(&state, "host").await, "conn"), pairs(&both));
    assert_eq!(only(open(&state, "bare").await, "conn"), []);
}

/// A connected node whose agent keeps snapshots with exposures.
async fn connected(state: &TestState, name: &str, last: u8, access: Access) {
    node(name, last, &[]).await;
    let agent = state.bus.agent().unwrap();
    // Only an enrolled node confirms a snapshot.
    db::set_nats_key(name, &format!("synthetic-{name}"))
        .await
        .unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    agent.keep_firewall(name, fake::Node::default());
    fake::announce_strict(state, name).await;
    db::firewall::set_access(name, access).await.unwrap();
    presence::test_come_online(state, name, Utc::now())
        .await
        .unwrap();
}

#[laravel::test(app = app)]
async fn only_changed_nodes_get_a_new_revision(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    for (name, last, access) in [
        ("data", 10, Access::Legacy),
        ("strict", 11, Access::Strict),
        ("dev", 12, Access::Legacy),
    ] {
        connected(&state, name, last, access).await;
    }
    let revisions = async || {
        let mut out = Vec::new();
        for name in ["data", "strict", "dev"] {
            let numbered = db::get_node(name).await.unwrap().unwrap().firewall;
            out.push(numbered.wanted.map_or(0, |wanted| wanted.revision));
        }
        out
    };
    refresh(&state, None).await;
    refresh(&state, None).await;
    assert_eq!(revisions().await, [1, 1, 1]);
    let agent = state.bus.agent().unwrap();
    let held = |name: &str| agent.firewall(name, |f| f.held.clone()).unwrap();
    let digest = held("data").digest();

    // An attachment touches the server's node alone.
    let shared = database("data", 5432, "10.44.0.10", None).await;
    let instance = instance_on("dev", "shop", "laravel-app", "active").await;
    let now = Utc::now();
    ddb::set_target(instance, "DB", shared, now).await.unwrap();
    refresh(&state, None).await;
    assert_eq!(revisions().await, [2, 1, 1]);
    let data = held("data");
    assert_eq!(data.exposures.len(), 1);
    // A legacy node holds the exposures and the same table: its digest, which names that one, did not change.
    assert_eq!((data.access, data.digest()), (Some(Access::Legacy), digest));

    // A grant to the Hub makes `dev` an administrator of every other node.
    db::access::add_grant("dev", SERVING_NODE, now)
        .await
        .unwrap();
    refresh(&state, None).await;
    assert_eq!(revisions().await, [3, 2, 1]);
    let dev: IpAddr = [10, 44, 0, 12].into();
    assert!(held("strict").source_sets[ADMIN_SET].contains(&dev));

    // Records that open nothing change nothing.
    route("a.example.test", "dev", "private", None).await;
    refresh(&state, None).await;
    assert_eq!(revisions().await, [3, 2, 1]);
}

/// The Hub gives the freed address of a node to nobody while a strict node may admit it as the former one.
#[laravel::test(app = app)]
async fn removal_and_readdressing_update_every_set(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    connected(&state, "strict", 10, Access::Strict).await;
    connected(&state, "legacy", 11, Access::Legacy).await;
    let now = Utc::now();
    for (name, last) in [("moves", 20), ("goes", 21)] {
        node(name, last, &[]).await;
        db::access::add_grant(name, SERVING_NODE, now)
            .await
            .unwrap();
    }
    refresh(&state, None).await;
    let agent = state.bus.agent().unwrap();
    let admits = |last: u8| {
        let address: IpAddr = [10, 44, 0, last].into();
        ["strict", "legacy"].map(|name| {
            let held = agent.firewall(name, |f| f.held.clone()).unwrap();
            held.source_sets[ADMIN_SET].contains(&address)
        })
    };
    assert_eq!([admits(20), admits(21)], [[true; 2]; 2]);
    let waiting = async |last: u8, node: &str| {
        let address = format!("10.44.0.{last}");
        db::address_waits::waiting(&address, node).await.unwrap()
    };

    db::access::set_address("moves", Some("10.44.0.22"))
        .await
        .unwrap();
    db::access::remove_node_grants("goes").await.unwrap();
    assert!(db::node_removal::delete("goes", false).await.unwrap());
    for last in [20, 21] {
        assert_eq!(waiting(last, "new").await, ["strict"], "{last}");
    }
    // It can go back to its own address at once.
    assert_eq!(waiting(20, "moves").await, Vec::<String>::new());
    refresh(&state, None).await;
    assert_eq!(
        [admits(20), admits(21), admits(22)],
        [[false; 2], [false; 2], [true; 2]]
    );
    reports(&state, "strict").await;
    for last in [20, 21] {
        assert_eq!(waiting(last, "new").await, Vec::<String>::new(), "{last}");
    }
}

/// A snapshot that was under way when the address was freed names it once more: what the node confirmed before is not enough.
#[laravel::test(app = app)]
async fn a_late_snapshot_with_a_freed_address_starts_the_wait_again(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    connected(&state, "strict", 10, Access::Strict).await;
    node("goes", 21, &[]).await;
    refresh(&state, None).await;
    let goes = "10.44.0.21";
    let waiting = async || db::address_waits::waiting(goes, "new").await.unwrap();
    db::node_removal::delete("goes", false).await.unwrap();
    let first = db::get_node("strict").await.unwrap().unwrap().firewall;
    let first = first.wanted.unwrap();
    let digest = first.digest;
    let number = async |revision, sources: &[&str]| {
        let wanted = orbit_proto::firewall::Applied { revision, digest };
        let beside = db::firewall::Beside {
            exposures: Some(digest),
            sources: sources.iter().map(|ip| ip.parse().unwrap()).collect(),
            ..Default::default()
        };
        db::firewall::number("strict", wanted, beside, None)
            .await
            .unwrap();
        wanted
    };
    let late = number(2, &[goes]).await;
    db::address_waits::confirmed("strict", first).await.unwrap();
    db::address_waits::confirmed("strict", late).await.unwrap();
    assert_eq!(waiting().await, ["strict"]);
    let without = number(3, &[]).await;
    assert_eq!(waiting().await, ["strict"]);
    db::address_waits::confirmed("strict", without)
        .await
        .unwrap();
    assert_eq!(waiting().await, Vec::<String>::new());
}

/// Reports what the node holds, and waits for the work that starts.
async fn reports(state: &TestState, node: &str) {
    let report = fake::report(state, node);
    presence::test_report(state, report, Utc::now())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[laravel::test(app = app)]
async fn an_offline_strict_node_blocks_reuse_of_the_address(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    connected(&state, "strict", 10, Access::Strict).await;
    node("goes", 21, &[]).await;
    db::access::add_grant("goes", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    refresh(&state, None).await;
    let agent = state.bus.agent().unwrap();
    let before = agent.firewall("strict", |f| f.applied());
    state.presence.forget("strict");

    db::access::remove_node_grants("goes").await.unwrap();
    db::node_removal::delete("goes", false).await.unwrap();
    let waiting = async || {
        db::address_waits::waiting("10.44.0.21", "new")
            .await
            .unwrap()
    };
    for _ in 0..3 {
        refresh(&state, None).await;
        assert_eq!(waiting().await, ["strict"]);
    }
    assert_eq!(agent.firewall("strict", |f| f.applied()), before);

    // It is back with its former table: that alone frees nothing.
    presence::test_come_online(&state, "strict", Utc::now())
        .await
        .unwrap();
    db::address_waits::confirmed("strict", before.unwrap())
        .await
        .unwrap();
    assert_eq!(waiting().await, ["strict"]);
    refresh(&state, None).await;
    reports(&state, "strict").await;
    assert_eq!(waiting().await, Vec::<String>::new());
}

/// HTTP/3 is UDP on the port the node's Caddy really has, wherever its HTTPS is.
#[laravel::test(app = app)]
async fn https_opens_udp_on_the_configured_port_and_stays_private(app: Application) {
    let state = crate::testing::state(&app).await;
    node("prod", 11, &["app-prod"]).await;
    let settings = orbit_proto::RoleSettings {
        caddy_http_port: Some(8480),
        caddy_https_port: Some(8444),
        ..Default::default()
    };
    db::node_settings::set_settings("prod", &settings)
        .await
        .unwrap();
    let udp = async || {
        let open = open(&state, "prod").await.into_keys();
        open.filter(|name| name.contains("-udp-"))
            .collect::<Vec<_>>()
    };
    let private = ["web-8444-udp-incus", "web-8444-udp-wireguard"];
    assert_eq!(udp().await, private);
    let records = Records::load(&state, None).await.unwrap();
    let staged = public_web(&records, records.node("prod").unwrap());
    let staged = staged.iter().map(Opening::name).collect::<BTreeSet<_>>();
    assert!(staged.contains("web-8444-udp-wan"), "{staged:?}");
    route("c.example.test", "prod", "public", None).await;
    assert!(udp().await.contains(&"web-8444-udp-wan".to_owned()));
}

/// A role whose first install failed never served, so it opens nothing and uses nothing. One that was active keeps its
/// ports when its removal, or an install over it, fails.
#[laravel::test(app = app)]
async fn a_failed_role_counts_only_when_it_was_active(app: Application) {
    let state = crate::testing::state(&app).await;
    node("edge", 10, &[]).await;
    node("mail", 11, &["mail-dev"]).await;
    node("dev", 12, &[]).await;
    let now = Utc::now();
    let counts = async || {
        let public = open(&state, "edge").await.into_keys();
        let public = public.filter(|name| name.ends_with("-wan")).count();
        (public, only(open(&state, "mail").await, "mailpit").len())
    };
    for (node, role) in [("edge", "ingress"), ("dev", "app-dev")] {
        db::set_role(node, role, "pending", now).await.unwrap();
    }
    assert_eq!(counts().await, (3, 1), "the install needs them");
    for (node, role) in [("edge", "ingress"), ("dev", "app-dev")] {
        db::fail_role_add(node, role, now).await.unwrap();
    }
    assert_eq!(counts().await, (0, 0));
    // Taking away what never ran opens nothing meanwhile.
    for (node, role) in [("edge", "ingress"), ("dev", "app-dev")] {
        db::set_role(node, role, "removing", now).await.unwrap();
    }
    assert_eq!(counts().await, (0, 0));

    for (node, role) in [("edge", "ingress"), ("dev", "app-dev")] {
        db::set_role(node, role, "active", now).await.unwrap();
        db::set_role(node, role, "removing", now).await.unwrap();
        db::fail_role_removal(node, role, now).await.unwrap();
    }
    assert_eq!(counts().await, (3, 1));
    // Once it is gone, another try starts from nothing.
    db::delete_role("edge", "ingress").await.unwrap();
    db::set_role("edge", "ingress", "pending", now)
        .await
        .unwrap();
    db::fail_role_add("edge", "ingress", now).await.unwrap();
    assert_eq!(counts().await, (0, 1));
}

/// A node that could not apply a revocation stays connected and keeps reporting what it had. It gets the same revision
/// again until it takes it.
#[laravel::test(app = app)]
async fn a_refused_revision_goes_out_again_over_the_same_connection(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    connected(&state, "strict", 10, Access::Strict).await;
    node("laptop", 11, &[]).await;
    db::access::add_grant("laptop", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    refresh(&state, None).await;
    let agent = state.bus.agent().unwrap();
    let orders = || {
        let runs = agent.runs();
        let apply = orbit_proto::action::FIREWALL_APPLY;
        runs.iter().filter(|run| run.kind == apply).count()
    };
    let admits = || {
        let held = agent.firewall("strict", |f| f.held.clone()).unwrap();
        held.source_sets[ADMIN_SET].contains(&IpAddr::from([10, 44, 0, 11]))
    };
    let wanted = async || {
        let node = db::get_node("strict").await.unwrap().unwrap();
        node.firewall.wanted.unwrap().revision
    };
    assert!(admits());
    let (first, sent) = (wanted().await, orders());

    agent.firewall("strict", |f| f.fails = Some("firewall.apply_failed"));
    db::access::remove_grant("laptop", SERVING_NODE)
        .await
        .unwrap();
    refresh(&state, None).await;
    reports(&state, "strict").await;
    assert!(admits());
    assert_eq!((wanted().await, orders()), (first + 1, sent + 1));

    agent.firewall("strict", |f| f.fails = None);
    refresh(&state, None).await;
    assert!(!admits());
    assert_eq!((wanted().await, orders()), (first + 1, sent + 2));
    // It has what the Hub wants now, by its answer and then by its report: nothing more goes out.
    refresh(&state, None).await;
    reports(&state, "strict").await;
    refresh(&state, None).await;
    assert_eq!((wanted().await, orders()), (first + 1, sent + 2));

    // A node that holds something this Hub never sent it stays an operator's.
    let mut ahead = agent.firewall("strict", |f| f.held.clone()).unwrap();
    ahead.revision += 5;
    ahead.exposures.clear();
    agent.firewall("strict", |f| f.held = Some(ahead.clone()));
    reports(&state, "strict").await;
    let sent = orders();
    for _ in 0..3 {
        refresh(&state, None).await;
    }
    assert_eq!(orders(), sent);
    assert_eq!(agent.firewall("strict", |f| f.held.clone()), Some(ahead));
}
