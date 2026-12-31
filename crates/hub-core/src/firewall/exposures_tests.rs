use std::sync::Arc;

use chrono::Utc;
use laravel::Application;
use orbit_proto::firewall::exposure::Access;
use serde_json::json;

use super::*;
use crate::bus::{Bus, fake::Agent};
use crate::db::clusters::{Fields, State};
use crate::db::databases::{self as ddb, NewDatabase};
use crate::db::websockets::Binding;
use crate::firewall::fake;
use crate::presence;
use crate::testing::{SERVING_IP, SERVING_NODE, TestState, instance_on, record_serving};

pub(in crate::firewall) fn app() -> Application {
    crate::testing::testing_with(|state| {
        let agent = Agent::new(|_, _| Ok(json!({})));
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
        state.serving_node = Some(SERVING_NODE.into());
    })
}

/// A node at `10.44.0.<last>` on WireGuard, with these roles.
pub(in crate::firewall) async fn node(name: &str, last: u8, roles: &[&str]) {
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

pub(in crate::firewall) async fn lan(name: &str, last: u8) {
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
pub(in crate::firewall) async fn database(
    node: &str,
    port: i64,
    address: &str,
    lan: Option<&str>,
) -> i64 {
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
pub(in crate::firewall) async fn process(node: &str, name: &str, ports: &[&str]) -> i64 {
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

pub(in crate::firewall) async fn route(
    domain: &str,
    node: &str,
    publication: &str,
    upstream: Option<&str>,
) -> i64 {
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
    let to = |node: &str| pairs(&[("reverb-8443-tcp-wireguard", node)]);
    let reverb = async |node: &str| only(open(&state, node).await, "reverb");
    // Attached, and no container was given a listener yet: which one it would pick opens nothing.
    assert_eq!(
        (reverb("aws").await, reverb("live").await),
        (vec![], vec![])
    );
    // `live` has its own listener, and `dev` was given the first one.
    for (node, listener) in [("dev", "aws"), ("live", "live")] {
        let given = Binding::To(listener.into());
        db::websockets::bind(instances[node], db::websockets::Side::Web, &given)
            .await
            .unwrap();
    }
    assert_eq!(reverb("aws").await, to("dev"));
    assert_eq!(reverb("live").await, []);

    // The role of `aws` cannot be removed, so Reverb may still run. An Instance that was given it keeps it. One that comes
    // later picks the other listener and never had this one, whatever their order.
    let web = db::websockets::Side::Web;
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
    db::websockets::bind(instances["other"], web, &Binding::To("live".into()))
        .await
        .unwrap();
    assert_eq!(reverb("aws").await, to("dev"));
    assert_eq!(reverb("live").await, to("other"));
    // A worker side counts for its own node.
    let worker = db::websockets::Side::Worker;
    db::instances::set_worker_node(instances["other"], Some("spare"), now)
        .await
        .unwrap();
    db::websockets::bind(instances["other"], worker, &Binding::To("aws".into()))
        .await
        .unwrap();
    assert_eq!(reverb("aws").await, to("dev,spare"));
    db::websockets::delete_target(instances["other"], 1)
        .await
        .unwrap();
    assert_eq!(reverb("aws").await, to("dev"));
    // Its last Instance got the other listener.
    db::websockets::bind(instances["dev"], web, &Binding::To("live".into()))
        .await
        .unwrap();
    assert_eq!(reverb("aws").await, []);
    assert_eq!(reverb("live").await, to("dev"));

    // One that never answered keeps nobody.
    db::delete_role("aws", "websocket").await.unwrap();
    db::set_role("aws", "websocket", "pending", now)
        .await
        .unwrap();
    db::websockets::bind(instances["dev"], web, &Binding::To("aws".into()))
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
        let proxied = records.proxied(route, &upstream);
        proxied.map(|(opening, _)| opening.node)
    };
    assert_eq!(to("proxy-one", 3000).as_deref(), Some("a-backend"));
    // Its own Cluster's node publishes nothing, so the Process of the other one is not what answers.
    assert_eq!(to("proxy-two", 3000), None);
    // No record says that this one shares a LAN with either.
    assert_eq!(to("outside", 3000), None);
    // On the same /24 outside both Clusters it could be either node, and a Process of one does not say which.
    lan("outside", 50).await;
    let records = Records::load(&state, None).await.unwrap();
    let upstream = "http://192.168.6.40:3000";
    assert!(records.proxied("outside", upstream).is_none());
}

/// Two Clusters have a service at the same LAN address and port: a database server in one, a Process in the other.
#[laravel::test(app = app)]
async fn an_endpoint_on_a_shared_lan_address_is_in_the_cluster_of_its_consumer(app: Application) {
    let state = crate::testing::state(&app).await;
    let now = Utc::now();
    for (cluster, consumer, backend, last) in [
        ("one", "dev-one", "a-cache", 10),
        ("two", "dev-two", "z-service", 20),
        ("three", "dev-three", "elsewhere", 30),
    ] {
        let fields = Fields {
            name: cluster.into(),
            tld: Some(cluster.into()),
        };
        let cluster = db::clusters::insert(&fields, now).await.unwrap();
        // The third Cluster has no node at the address.
        let address = if last == 30 { 41 } else { 40 };
        for (name, last, address) in [(consumer, last, 30), (backend, last + 1, address)] {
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
        let found = openings.map(|o| (o.node, o.service, o.path));
        found.collect::<Vec<_>>()
    };
    let at = |node: &str, service: &str| vec![(node.to_owned(), service.to_owned(), Path::Docker)];
    assert_eq!(found("dev-one", &[]), at("a-cache", "database"));
    assert_eq!(found("dev-two", &[]), at("z-service", "process"));
    assert_eq!(found("dev-three", &[]), []);
    // What the attachment itself leads to comes first. On another Cluster's LAN nobody gets in.
    let known = EndpointNode {
        node: "z-service".into(),
        address: "192.168.6.40".into(),
        port: 6379,
    };
    let known = [known];
    assert_eq!(found("dev-one", &known), at("z-service", "process"));
    let elsewhere = records.endpoints("dev-one", &access, &known);
    assert!(records.sources(&elsewhere[0]).is_err());
    let own = records.endpoints("dev-two", &access, &known);
    assert_eq!(records.sources(&own[0]), Ok(vec![[192, 168, 6, 30].into()]));
}

/// What an endpoint needs open: a listener of the node itself also before its role is active, nothing on the consumer's own
/// node, and nothing that anyone could use at an address the node lost.
#[laravel::test(app = app)]
async fn an_endpoint_names_what_answers_there(app: Application) {
    let state = crate::testing::state(&app).await;
    for (name, last) in [("dev", 10), ("events", 11), ("data", 12)] {
        node(name, last, &[]).await;
    }
    db::set_role("events", "websocket", "pending", Utc::now())
        .await
        .unwrap();
    let listener = NodeRecord {
        node: "events".into(),
        epoch: "epoch".into(),
        revision: 1,
        address: "10.44.0.11".into(),
        bridge_address: None,
        applied_at: Utc::now(),
    };
    db::websockets::record_node(&listener).await.unwrap();
    database("data", 5432, "10.44.0.12", None).await;
    let records = Records::load(&state, None).await.unwrap();
    let access = json!({"endpoints": [
        {"address": "10.44.0.11", "port": REVERB_PORT},
        {"address": "10.44.0.12", "port": 5432},
        {"address": "198.51.100.7", "port": 5432},
    ]});
    let found = |consumer: &str| {
        let openings = records.endpoints(consumer, &access, &[]).into_iter();
        let found = openings.map(|o| (o.node, o.service, o.port, o.path));
        found.collect::<Vec<_>>()
    };
    let listener = ("events".into(), REVERB.into(), 8443, Path::Host);
    let server = ("data".into(), DATABASE.into(), 5432, Path::Docker);
    assert_eq!(found("dev"), [listener.clone(), server]);
    assert_eq!(found("data"), [listener]);

    let lost = json!({"endpoints": [{"address": "192.168.6.12", "port": 5432}]});
    let known = [EndpointNode {
        node: "data".into(),
        address: "192.168.6.12".into(),
        port: 5432,
    }];
    let openings = records.endpoints("dev", &lost, &known);
    let refused = records.sources(&openings[0]).unwrap_err();
    assert!(refused.contains("192.168.6.12"), "{refused}");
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
pub(in crate::firewall) async fn connected(
    state: &TestState,
    name: &str,
    last: u8,
    access: Access,
) {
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
    refresh(&state).await;
    refresh(&state).await;
    assert_eq!(revisions().await, [1, 1, 1]);
    let agent = state.bus.agent().unwrap();
    let held = |name: &str| agent.firewall(name, |f| f.held.clone()).unwrap();
    let digest = held("data").digest();

    // An attachment touches the server's node alone.
    let shared = database("data", 5432, "10.44.0.10", None).await;
    let instance = instance_on("dev", "shop", "laravel-app", "active").await;
    let now = Utc::now();
    ddb::set_target(instance, "DB", shared, now).await.unwrap();
    refresh(&state).await;
    assert_eq!(revisions().await, [2, 1, 1]);
    let data = held("data");
    assert_eq!(data.exposures.len(), 1);
    // A legacy node holds the exposures and the same table: its digest, which names that one, did not change.
    assert_eq!((data.access, data.digest()), (Some(Access::Legacy), digest));

    // A grant to the Hub makes `dev` an administrator of every other node.
    db::access::add_grant("dev", SERVING_NODE, now)
        .await
        .unwrap();
    refresh(&state).await;
    assert_eq!(revisions().await, [3, 2, 1]);
    let dev: IpAddr = [10, 44, 0, 12].into();
    assert!(held("strict").source_sets[ADMIN_SET].contains(&dev));

    // Records that open nothing change nothing.
    route("a.example.test", "dev", "private", None).await;
    refresh(&state).await;
    assert_eq!(revisions().await, [3, 2, 1]);
}

/// A node that is gone, or has another address, leaves every source set at its former one. The Hub gives that address to nobody
/// else while a strict node may admit it as the former one.
#[laravel::test(app = app)]
async fn removal_and_readdressing_update_every_set(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    let both = ["strict", "strict-2"];
    for (name, last) in both.into_iter().zip([10, 12]) {
        connected(&state, name, last, Access::Strict).await;
    }
    connected(&state, "legacy", 11, Access::Legacy).await;
    let now = Utc::now();
    for (name, last) in [("moves", 20), ("goes", 21)] {
        node(name, last, &[]).await;
        db::access::add_grant(name, SERVING_NODE, now)
            .await
            .unwrap();
    }
    refresh(&state).await;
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
        assert_eq!(waiting(last, "new").await, both, "{last}");
    }
    // It can go back to its own address at once.
    assert_eq!(waiting(20, "moves").await, NOBODY);
    refresh(&state).await;
    assert_eq!(
        [admits(20), admits(21), admits(22)],
        [[false; 2], [false; 2], [true; 2]]
    );
    // Each strict node confirms for itself.
    reports(&state, "strict").await;
    for last in [20, 21] {
        assert_eq!(waiting(last, "new").await, ["strict-2"], "{last}");
    }
    reports(&state, "strict-2").await;
    for last in [20, 21] {
        assert_eq!(waiting(last, "new").await, NOBODY, "{last}");
    }
}

/// Nobody waits.
const NOBODY: [&str; 0] = [];

/// The strict node `strict`, which admits `goes` at `10.44.0.21` to SSH.
async fn strict_admits_goes(state: &TestState) {
    record_serving().await;
    connected(state, "strict", 10, Access::Strict).await;
    node("goes", 21, &[]).await;
    db::access::add_grant("goes", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    refresh(state).await;
}

async fn goes_leaves() {
    db::access::remove_node_grants("goes").await.unwrap();
    assert!(db::node_removal::delete("goes", false).await.unwrap());
}

/// The strict nodes for which nobody new gets `10.44.0.21`.
async fn waiting_for_goes() -> Vec<String> {
    db::address_waits::waiting("10.44.0.21", "new")
        .await
        .unwrap()
}

/// A snapshot that was under way when the address was freed names it once more. What the node confirmed before is not enough,
/// also when that ended the wait already.
#[laravel::test(app = app)]
async fn a_late_snapshot_with_a_freed_address_starts_the_wait_again(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    connected(&state, "strict", 10, Access::Strict).await;
    refresh(&state).await;
    let current = async || {
        let node = db::get_node("strict").await.unwrap().unwrap();
        node.firewall.wanted.unwrap()
    };
    let digest = current().await.digest;
    let number = async |revision, sources: &[&str]| {
        let wanted = orbit_proto::firewall::Applied { revision, digest };
        let beside = db::firewall::Beside {
            exposures: Some(digest),
            sources: Some(sources.iter().map(|ip| ip.parse().unwrap()).collect()),
            ..Default::default()
        };
        db::firewall::number("strict", wanted, beside, None)
            .await
            .unwrap();
        wanted
    };
    let confirmed = async |applied| {
        db::address_waits::confirmed("strict", applied)
            .await
            .unwrap();
    };
    for ended_before in [false, true] {
        node("goes", 21, &[]).await;
        let first = current().await;
        db::node_removal::delete("goes", false).await.unwrap();
        // The node never admitted it: any word of this revision will do.
        assert_eq!(waiting_for_goes().await, ["strict"]);
        if ended_before {
            confirmed(first).await;
            assert_eq!(waiting_for_goes().await, NOBODY);
        }
        let late = number(first.revision + 1, &["10.44.0.21"]).await;
        for earlier in [first, late] {
            confirmed(earlier).await;
            assert_eq!(waiting_for_goes().await, ["strict"]);
        }
        let without = number(first.revision + 2, &[]).await;
        for earlier in [first, late] {
            confirmed(earlier).await;
            assert_eq!(waiting_for_goes().await, ["strict"]);
        }
        confirmed(without).await;
        assert_eq!(waiting_for_goes().await, NOBODY);
    }
}

#[laravel::test(app = app)]
async fn an_offline_strict_node_blocks_reuse_of_the_address(app: Application) {
    let state = crate::testing::state(&app).await;
    strict_admits_goes(&state).await;
    let agent = state.bus.agent().unwrap();
    let before = agent.firewall("strict", |f| f.held.clone());
    state.presence.forget("strict");
    goes_leaves().await;
    for _ in 0..3 {
        refresh(&state).await;
        assert_eq!(waiting_for_goes().await, ["strict"]);
    }
    assert_eq!(agent.firewall("strict", |f| f.held.clone()), before);
    // The Hub does not take it for itself either.
    let serving = crate::Serving {
        node: "hub-2".into(),
        address: [10, 44, 0, 21].into(),
    };
    let refused = crate::access::record_serving(&serving).await.unwrap_err();
    assert!(refused.to_string().contains("the firewall of strict"));
    assert!(db::get_node("hub-2").await.unwrap().is_none());

    // It is back with its former table, and does not take another: its word for that one frees nothing.
    agent.firewall("strict", |f| f.fails = Some("firewall.apply_failed"));
    presence::test_come_online(&state, "strict", Utc::now())
        .await
        .unwrap();
    reports(&state, "strict").await;
    refresh(&state).await;
    reports(&state, "strict").await;
    assert_eq!(agent.firewall("strict", |f| f.held.clone()), before);
    assert_eq!(waiting_for_goes().await, ["strict"]);

    // The Hub numbered one without the address meanwhile. That the node took it, its next report says.
    agent.firewall("strict", |f| f.fails = None);
    refresh(&state).await;
    assert_eq!(waiting_for_goes().await, ["strict"]);
    reports(&state, "strict").await;
    assert_eq!(waiting_for_goes().await, NOBODY);
}

/// Another Hub's revision can be higher and still name the address.
#[laravel::test(app = app)]
async fn a_revision_this_hub_never_issued_ends_no_wait(app: Application) {
    let state = crate::testing::state(&app).await;
    strict_admits_goes(&state).await;
    let agent = state.bus.agent().unwrap();
    let mut other = agent.firewall("strict", |f| f.held.clone()).unwrap();
    other.revision += 5;
    goes_leaves().await;
    refresh(&state).await;
    let taken = agent.firewall("strict", |f| f.held.replace(other));
    reports(&state, "strict").await;
    assert_eq!(waiting_for_goes().await, ["strict"]);
    agent.firewall("strict", |f| f.held = taken.clone());
    reports(&state, "strict").await;
    assert_eq!(waiting_for_goes().await, NOBODY);
}

#[laravel::test(app = app)]
async fn legacy_nodes_and_removed_strict_nodes_hold_no_address(app: Application) {
    let state = crate::testing::state(&app).await;
    strict_admits_goes(&state).await;
    connected(&state, "legacy", 11, Access::Legacy).await;
    refresh(&state).await;
    for name in ["strict", "legacy"] {
        state.presence.forget(name);
    }
    goes_leaves().await;
    assert_eq!(waiting_for_goes().await, ["strict"]);
    let rows = async || {
        let count = "SELECT COUNT(*) FROM wireguard_address_waits";
        sql(count).unwrap().scalar::<i64>().await.unwrap()
    };
    assert_eq!(rows().await, Some(1));
    assert!(db::node_removal::delete("strict", false).await.unwrap());
    assert_eq!(waiting_for_goes().await, NOBODY);
    assert_eq!(
        rows().await,
        Some(0),
        "not the strict node's own address either"
    );
}

/// The release before gives numbers without their addresses, and frees one without a wait. This one learns from the last
/// snapshot it knows that the node may admit it.
#[laravel::test(app = app)]
async fn an_address_that_an_earlier_release_freed_waits_too(app: Application) {
    let state = crate::testing::state(&app).await;
    strict_admits_goes(&state).await;
    state.presence.forget("strict");
    goes_leaves().await;
    for earlier in [
        "DELETE FROM wireguard_address_waits",
        "UPDATE nodes SET firewall_revision = firewall_revision + 1 WHERE name = 'strict'",
    ] {
        sql(earlier).unwrap().statement().await.unwrap();
    }
    assert_eq!(waiting_for_goes().await, ["strict"]);
    presence::test_come_online(&state, "strict", Utc::now())
        .await
        .unwrap();
    refresh(&state).await;
    assert_eq!(waiting_for_goes().await, ["strict"]);
    reports(&state, "strict").await;
    assert_eq!(waiting_for_goes().await, NOBODY);
}

/// Reports what the node holds, and waits for the work that starts.
pub(in crate::firewall) async fn reports(state: &TestState, node: &str) {
    let report = fake::report(state, node);
    presence::test_report(state, report, Utc::now())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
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

/// A node whose firewall another sender holds, such as a long converge, is left to a later turn. The others do not wait for it.
#[laravel::test(app = app)]
async fn a_busy_node_holds_up_no_other(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    for (name, last) in [("busy", 10), ("free", 11)] {
        connected(&state, name, last, Access::Legacy).await;
    }
    let numbered = async |name: &str| {
        let node = db::get_node(name).await.unwrap().unwrap();
        node.firewall.wanted.is_some()
    };
    let key = crate::locks::Key::new(crate::locks::ResourceKind::FirewallSend, "busy");
    let claim = state.locks.try_claim([key]).unwrap();
    refresh(&state).await;
    assert_eq!(
        (numbered("busy").await, numbered("free").await),
        (false, true)
    );
    drop(claim);
    refresh(&state).await;
    assert!(numbered("busy").await);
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
    refresh(&state).await;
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
    refresh(&state).await;
    reports(&state, "strict").await;
    assert!(admits());
    assert_eq!((wanted().await, orders()), (first + 1, sent + 1));

    agent.firewall("strict", |f| f.fails = None);
    refresh(&state).await;
    assert!(!admits());
    assert_eq!((wanted().await, orders()), (first + 1, sent + 2));
    // It has what the Hub wants now, by its answer and then by its report: nothing more goes out.
    refresh(&state).await;
    reports(&state, "strict").await;
    refresh(&state).await;
    assert_eq!((wanted().await, orders()), (first + 1, sent + 2));

    // A node that holds something this Hub never sent it stays an operator's.
    let mut ahead = agent.firewall("strict", |f| f.held.clone()).unwrap();
    ahead.revision += 5;
    ahead.exposures.clear();
    agent.firewall("strict", |f| f.held = Some(ahead.clone()));
    reports(&state, "strict").await;
    let sent = orders();
    for _ in 0..3 {
        refresh(&state).await;
    }
    assert_eq!(orders(), sent);
    assert_eq!(agent.firewall("strict", |f| f.held.clone()), Some(ahead));
}

/// A VPN, and with it the private DNS: each node answers as `<node>.fleet.test`.
pub(in crate::firewall) async fn private_names() {
    let vpn = db::vpn::Settings {
        address: "10.44.0.1/24".into(),
        listen_port: 51820,
        endpoint: None,
        domain: "fleet.test".into(),
        hub_node: None,
        imported_domains: Vec::new(),
        zone_digest: None,
        applied_input: None,
        peer_policy: None,
        converged_at: None,
    };
    db::vpn::set_settings(&vpn, Utc::now()).await.unwrap();
}

/// A Route's upstream can be a name. What the private DNS answers its proxy counts, as that address does.
#[laravel::test(app = app)]
async fn an_upstream_with_a_private_name_admits_its_proxy(app: Application) {
    let state = crate::testing::state(&app).await;
    for (name, last) in [("services", 10), ("edge", 11), ("other", 12)] {
        node(name, last, &[]).await;
    }
    process("services", "panel", &["10.44.0.10:3000:80"]).await;
    process("services", "search", &["10.44.0.10:7700:80"]).await;
    let proxy = async |domain: &str, node: &str, upstream: &str| {
        route(domain, node, "private", Some(upstream)).await;
    };
    // A node's own name, in any case, and a name that only a private Route has.
    proxy("a.example.test", "edge", "http://Services.fleet.test:3000").await;
    let named = route("search.internal.test", "services", "private", None).await;
    db::routes::set_status(named, "active", Utc::now())
        .await
        .unwrap();
    proxy("b.example.test", "edge", "http://search.internal.test:7700").await;
    // Names the private DNS does not have, one of them public, lead to no node of the fleet.
    proxy("c.example.test", "other", "http://unknown.fleet.test:3000").await;
    proxy(
        "d.example.test",
        "other",
        "http://services.example.com:3000",
    )
    .await;
    // Without a VPN there is no private DNS.
    let open = async || only(open(&state, "services").await, "process");
    assert_eq!(open().await, []);
    private_names().await;
    let expected = [
        ("process-3000-tcp-wireguard-docker", "edge"),
        ("process-7700-tcp-wireguard-docker", "edge"),
    ];
    assert_eq!(open().await, pairs(&expected));
}

#[laravel::test(app = app)]
async fn a_node_has_no_exposure_to_itself(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    node("all", 10, &["app-dev", "mail-dev"]).await;
    process("all", "panel", &["10.44.0.10:3000:80"]).await;
    let upstream = Some("http://10.44.0.10:3000");
    route("panel.example.test", "all", "private", upstream).await;
    let shared = database("all", 5432, "10.44.0.10", None).await;
    let instance = instance_on("all", "shop", "laravel-app", "active").await;
    let now = Utc::now();
    ddb::set_target(instance, "DB", shared, now).await.unwrap();
    let services = async || {
        let open = open(&state, "all").await.into_iter();
        open.filter(|(name, _)| !name.starts_with("web-"))
            .collect::<Vec<_>>()
    };
    assert_eq!(services().await, []);
    // Another node with the same uses is let in, alone.
    node("near", 11, &["app-dev"]).await;
    route("other.example.test", "near", "private", upstream).await;
    let expected = [
        ("mailpit-1025-tcp-wireguard", "near"),
        ("process-3000-tcp-wireguard-docker", "near"),
    ];
    assert_eq!(services().await, pairs(&expected));
    // Nor is the Hub's own node an administrator of itself.
    assert_eq!(derived(&state, SERVING_NODE).await.admin, BTreeMap::new());
}

/// What a fixture extension declares, and how often it can still say so before it fails.
struct Declares {
    exposures: Vec<orbit_extension::NodeExposure>,
    cleanups: Vec<orbit_extension::CleanupExposure>,
    answers: usize,
    asked: usize,
}

type Declaring = std::sync::Mutex<Declares>;

const fn declares() -> Declaring {
    std::sync::Mutex::new(Declares {
        exposures: Vec::new(),
        cleanups: Vec::new(),
        answers: 0,
        asked: 0,
    })
}

/// Each belongs to one test: tests run beside each other, and the registry is the process's.
static EXPORTER: Declaring = declares();
static COUNTER: Declaring = declares();
static ENDPOINT: Declaring = declares();
/// The Hub asks for its cleanup whatever is enabled, so other tests see it too: its hosts are in this one alone.
static LEAVER: Declaring = declares();
const EXPORTER_PORT: u16 = 9100;

struct Fixture(&'static str, &'static Declaring);

impl orbit_extension::Extension for Fixture {
    fn slug(&self) -> &'static str {
        self.0
    }

    fn description(&self) -> &'static str {
        "A service on a node."
    }

    fn node_exposures<'a>(
        &'a self,
        _nodes: &'a [orbit_extension::NodeFacts],
    ) -> futures::future::BoxFuture<
        'a,
        orbit_extension::HostResult<Vec<orbit_extension::NodeExposure>>,
    > {
        Box::pin(async {
            let mut declares = self.1.lock().unwrap();
            declares.asked += 1;
            let Some(left) = declares.answers.checked_sub(1) else {
                let failure = "synthetic failure";
                return Err(orbit_extension::Refusal::conflict(
                    "exporter.unavailable",
                    failure,
                ));
            };
            declares.answers = left;
            Ok(declares.exposures.clone())
        })
    }

    fn cleanup_exposures(
        &self,
    ) -> futures::future::BoxFuture<
        '_,
        orbit_extension::HostResult<Vec<orbit_extension::CleanupExposure>>,
    > {
        Box::pin(async { Ok(self.1.lock().unwrap().cleanups.clone()) })
    }
}

fn register_fixtures() {
    crate::extensions::register(|| {
        let mut registry = orbit_extension::Registry::new();
        registry.register(Fixture("exporter", &EXPORTER));
        registry.register(Fixture("counter", &COUNTER));
        registry.register(Fixture("endpoint", &ENDPOINT));
        registry.register(Fixture("leaver", &LEAVER));
        registry
    });
}

/// An extension that cannot answer changes nothing anywhere: leaving out what it did not say would close it.
#[laravel::test(app = app)]
async fn an_enabled_extension_declares_the_ports_of_its_services(app: Application) {
    register_fixtures();
    let state = crate::testing::state(&app).await;
    record_serving().await;
    connected(&state, "watched", 10, Access::Legacy).await;
    lan("watched", 10).await;
    for (name, last) in [("scraper", 11), ("other", 12)] {
        node(name, last, &[]).await;
    }
    let declare = |consumers: Option<&[&str]>| {
        let mut declares = EXPORTER.lock().unwrap();
        declares.answers = consumers.map_or(0, |_| usize::MAX);
        declares.exposures = vec![orbit_extension::NodeExposure {
            node: "watched".into(),
            service: "exporter",
            port: EXPORTER_PORT,
            consumers: consumers
                .unwrap_or_default()
                .iter()
                .map(|&name| name.to_owned())
                .collect(),
            hub: true,
        }];
    };
    let exporter = async || only(open(&state, "watched").await, "exporter");
    declare(Some(&["scraper"]));
    assert_eq!(exporter().await, [], "it is off");
    db::extensions::set("exporter", true).await.unwrap();
    let who = format!("{SERVING_NODE},scraper");
    let host = pairs(&[("exporter-9100-tcp-wireguard", &who)]);
    let docker = pairs(&[("exporter-9100-tcp-wireguard-docker", &who)]);
    assert_eq!(exporter().await, host);

    // The node keeps its revision while the extension fails, whatever else changed.
    let revision = async || {
        let node = db::get_node("watched").await.unwrap().unwrap();
        node.firewall.wanted.map(|wanted| wanted.revision)
    };
    refresh(&state).await;
    let agent = state.bus.agent().unwrap();
    let held = || agent.firewall("watched", |f| f.held.clone());
    let (before, holds) = (revision().await, held());
    assert_eq!(before, Some(1));
    declare(None);
    db::access::add_grant("other", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    for _ in 0..2 {
        refresh(&state).await;
    }
    assert_eq!((revision().await, held()), (before, holds));
    declare(Some(&["scraper"]));
    refresh(&state).await;
    assert_eq!(revision().await, Some(2));

    // A container on the LAN address leaves WireGuard to the node's own listener. A Route to that container goes through
    // Docker on that LAN all the same.
    lan("other", 12).await;
    let on_lan = process("watched", "panel", &["192.168.6.10:9100:80"]).await;
    let upstream = Some("http://192.168.6.10:9100");
    route("panel.example.test", "other", "private", upstream).await;
    assert_eq!(exporter().await, host);
    let panel = async || only(open(&state, "watched").await, "process");
    let lan_docker = pairs(&[("process-9100-tcp-lan-docker", "other")]);
    assert_eq!(panel().await, lan_docker);
    db::processes::delete_process(on_lan).await.unwrap();
    for address in ["10.44.0.10", "0.0.0.0"] {
        let published = format!("{address}:9100:80");
        let id = process("watched", "exporter", &[&published]).await;
        assert_eq!(exporter().await, docker, "{address}");
        db::processes::delete_process(id).await.unwrap();
    }

    // An Operation can replace what a record stands for, so what it uses stays open until it ended.
    let uses = EXPORTER.lock().unwrap().exposures.clone();
    let op = crate::operations::record("watched", "proof.path", json!({})).await;
    let replaced = crate::operations::run_and_wait(&state, op.unwrap(), move |state| async move {
        crate::firewall::paths::open_extension(&state, &uses).await?;
        declare(Some(&[]));
        assert_eq!(only(open(&state, "watched").await, "exporter"), host);
        Ok(json!({}))
    });
    let replaced = replaced.await.unwrap();
    assert_eq!(replaced.status, db::Status::Succeeded, "{replaced:?}");
    let hub = pairs(&[("exporter-9100-tcp-wireguard", SERVING_NODE)]);
    assert_eq!(exporter().await, hub);
    // Keeping a port asks nothing of its node, which can be away.
    declare(Some(&["scraper"]));
    let uses = EXPORTER.lock().unwrap().exposures.clone();
    let op = crate::operations::record("watched", "proof.path", json!({})).await;
    let kept = crate::operations::run_and_wait(&state, op.unwrap(), move |state| async move {
        crate::firewall::paths::keep_extension(&state, &uses).await?;
        declare(Some(&[]));
        let who = format!("{SERVING_NODE},scraper");
        let host = pairs(&[("exporter-9100-tcp-wireguard", &who)]);
        assert_eq!(only(open(&state, "watched").await, "exporter"), host);
        Ok(json!({}))
    });
    assert_eq!(kept.await.unwrap().status, db::Status::Succeeded);
    assert_eq!(exporter().await, hub);
    db::extensions::set("exporter", false).await.unwrap();
    assert_eq!(exporter().await, []);
}

/// An endpoint by name opens what its address opens, for each consumer where the private DNS sends it.
#[laravel::test(app = app)]
async fn an_endpoint_opens_its_port_on_the_node_that_each_consumer_reaches(app: Application) {
    register_fixtures();
    let state = crate::testing::state(&app).await;
    record_serving().await;
    private_names().await;
    for (name, last, roles) in [
        ("models", 10, &["app-prod"] as &[_]),
        ("dev", 11, &["app-dev"]),
        ("other", 12, &["app-dev"]),
        ("plain", 13, &[]),
    ] {
        node(name, last, roles).await;
    }
    let now = Utc::now();
    for (domain, publication) in [("ai.example.test", "private"), ("ai.example.com", "public")] {
        let id = route(domain, "models", publication, None).await;
        db::routes::set_status(id, "active", now).await.unwrap();
    }
    db::extensions::set("endpoint", true).await.unwrap();
    let declare = |host: &str, port: u16| {
        let mut declares = ENDPOINT.lock().unwrap();
        declares.answers = usize::MAX;
        declares.exposures = vec![orbit_extension::NodeExposure {
            node: host.into(),
            service: "endpoint",
            port,
            consumers: vec!["dev".into()],
            hub: true,
        }];
    };
    // Every node that opens something for it, with who gets in.
    let opened = async |host: &str, port: u16| {
        declare(host, port);
        let records = Records::load(&state, None).await.unwrap();
        let nodes = records.fleet.nodes.iter();
        let declared = nodes.flat_map(|node| {
            let ours = |d: &Declared| d.reasons.contains(&record("extension endpoint"));
            let exposures = records.derive(node).exposures.into_iter().filter(ours);
            exposures.map(|d| (node.name.clone(), d))
        });
        declared.collect::<Vec<_>>()
    };

    let by_address = opened("10.44.0.10", 8317).await;
    let [(on, declared)] = &by_address[..] else {
        panic!("{by_address:?}");
    };
    assert_eq!(on, "models");
    assert_eq!(declared.exposure.name, "endpoint-8317-tcp-wireguard");
    let own = Destination::Address([10, 44, 0, 10].into());
    assert_eq!(declared.exposure.destination, own);
    let consumers = declared.consumers.as_ref().unwrap().keys();
    assert!(consumers.eq(["dev", SERVING_NODE]));
    // The node's own name in any case, and that of a Route on a port the Route does not serve.
    for name in ["Models.fleet.test.", "ai.example.test."] {
        assert_eq!(opened(name, 8317).await, by_address, "{name}");
    }
    // On a web port too, unless a Route serves the name there. That one has its web access.
    for port in [80, 443] {
        let by_address = opened("10.44.0.10", port).await;
        assert_eq!(by_address.len(), 1);
        assert_eq!(opened("models.fleet.test.", port).await, by_address);
        assert_eq!(opened("ai.example.test.", port).await, []);
    }
    // Names and addresses of no node, a public Route's name, and a host the DNS does not know that is called as a node.
    for host in [
        "unknown.fleet.test.",
        "services.example.com.",
        "ai.example.com.",
        "plain.",
        "203.0.113.9",
        "127.0.0.1",
    ] {
        assert_eq!(opened(host, 8317).await, [], "{host}");
    }

    // A container that publishes the port is reached through Docker, by name as by address.
    let id = process("models", "router", &["10.44.0.10:8317:8317"]).await;
    let docker = opened("10.44.0.10", 8317).await;
    assert_eq!(docker[0].1.exposure.path, Path::Docker);
    assert_eq!(opened("models.fleet.test.", 8317).await, docker);
    db::processes::delete_process(id).await.unwrap();

    // The private DNS can answer one node another address.
    let seed = crate::testing::seed_private_dns_record;
    seed("record", "split.example.test", "10.44.0.10", "").await;
    seed("record", "split.example.test", "10.44.0.12", "dev").await;
    let who = |opened: Vec<(String, Declared)>| {
        let who = opened.into_iter().map(|(node, declared)| {
            let consumers = declared.consumers.unwrap().into_keys();
            (node, consumers.collect::<Vec<_>>().join(","))
        });
        who.collect::<BTreeMap<_, _>>()
    };
    let split = [("models", SERVING_NODE), ("other", "dev")];
    assert_eq!(
        who(opened("split.example.test.", 8317).await),
        pairs(&split).into_iter().collect()
    );

    // At a LAN address the node opens the port on that LAN, to the consumers that are there.
    lan("models", 10).await;
    lan("dev", 11).await;
    let on_lan = opened("192.168.6.10", 8317).await;
    assert_eq!(on_lan[0].1.exposure.zone, Zone::ClusterLan);
    assert_eq!(
        who(on_lan),
        pairs(&[("models", "dev")]).into_iter().collect()
    );

    // A Route in a Cluster is served by the Router, at whose address its name answers.
    let fields = Fields {
        name: "home".into(),
        tld: None,
    };
    let cluster = db::clusters::insert(&fields, now).await.unwrap();
    for member in ["models", "other"] {
        db::clusters::add_member(cluster, member, now)
            .await
            .unwrap();
    }
    let (router, active) = (Some("other"), Some("active"));
    db::clusters::set_router(cluster, router, active, None, State::Active, now)
        .await
        .unwrap();
    seed("record", "ai.example.test", "10.44.0.12", "").await;
    assert_eq!(opened("ai.example.test.", 443).await, []);
    let at_router = who(opened("ai.example.test.", 8317).await);
    let both = format!("dev,{SERVING_NODE}");
    assert_eq!(at_router, pairs(&[("other", &both)]).into_iter().collect());

    db::extensions::set("endpoint", false).await.unwrap();
    assert_eq!(opened("10.44.0.10", 8317).await, []);
}

/// What an extension still has to clean up keeps the Hub's way there and nobody else's, whatever its switch says.
#[laravel::test(app = app)]
async fn a_cleanup_keeps_its_port_open_to_the_hub_alone_while_nothing_is_enabled(app: Application) {
    register_fixtures();
    let state = crate::testing::state(&app).await;
    record_serving().await;
    private_names().await;
    node("leaver-host", 240, &[]).await;
    node("dev", 11, &["app-dev"]).await;
    let old = ["10.44.0.240", "leaver-host.fleet.test."];
    let set = |exposures: &[(&str, u16)], cleanups: &[(&str, u16)]| {
        let mut declares = LEAVER.lock().unwrap();
        declares.answers = usize::MAX;
        let service = "leaver";
        let exposure = |&(node, port): &(&str, u16)| orbit_extension::NodeExposure {
            node: node.to_owned(),
            service,
            port,
            consumers: vec!["dev".into()],
            hub: true,
        };
        declares.exposures = exposures.iter().map(exposure).collect();
        let cleanup = |&(node, port): &(&str, u16)| orbit_extension::CleanupExposure {
            node: node.to_owned(),
            service,
            port,
        };
        declares.cleanups = cleanups.iter().map(cleanup).collect();
    };
    let leaver = async || only(open(&state, "leaver-host").await, "leaver");
    let hub_only = pairs(&[("leaver-8317-tcp-wireguard", SERVING_NODE)]);
    assert_eq!(db::extensions::enabled().await.unwrap(), [""; 0]);
    for host in old {
        // What the extension itself uses stays out while it is off.
        set(&[(host, 8318)], &[(host, 8317)]);
        assert_eq!(leaver().await, hub_only, "{host}");
    }
    set(&[(old[0], 8318)], &[]);
    assert_eq!(leaver().await, []);

    // Beside a new endpoint on the same node, the end of the cleanup closes the old port and leaves the new one as it was.
    db::extensions::set("leaver", true).await.unwrap();
    let new = async || {
        let exposures = derived(&state, "leaver-host").await.exposures.into_iter();
        let mut new = exposures.filter(|d| d.exposure.port.get() == 8318);
        new.next().unwrap()
    };
    let who = format!("dev,{SERVING_NODE}");
    let current = ("leaver-8318-tcp-wireguard", &*who);
    set(&[(old[0], 8318)], &[(old[1], 8317)]);
    let before = new().await;
    let both = pairs(&[("leaver-8317-tcp-wireguard", SERVING_NODE), current]);
    assert_eq!(leaver().await, both);
    set(&[(old[0], 8318)], &[]);
    assert_eq!(leaver().await, pairs(&[current]));
    assert_eq!(new().await, before);
    // And the port of the endpoint in use keeps its consumers beside a cleanup there, and after it.
    set(&[(old[0], 8318)], &[(old[1], 8318)]);
    assert_eq!(leaver().await, pairs(&[current]));
}

/// A side whose listener nobody knows is let in nowhere for it, and the nodes that may have it say so.
#[laravel::test(app = app)]
async fn an_unresolved_listener_is_named_and_admits_nobody(app: Application) {
    let state = crate::testing::state(&app).await;
    node("reverb", 10, &["websocket"]).await;
    node("dev", 11, &[]).await;
    node("next", 12, &["websocket"]).await;
    let host = "UPDATE nodes SET host = wireguard_ip WHERE wireguard_ip IS NOT NULL";
    sql(host).unwrap().statement().await.unwrap();
    let now = Utc::now();
    // Another listener, active and free to pick.
    let listener = NodeRecord {
        node: "next".into(),
        epoch: "e".into(),
        revision: 1,
        address: "10.44.0.12".into(),
        bridge_address: None,
        applied_at: now,
    };
    db::websockets::record_node(&listener).await.unwrap();
    let secret = db::encrypt("synthetic".to_owned()).await.unwrap();
    let app_row = "INSERT INTO websocket_apps (id, name, app_id, key, secret, credential_generation, created_at, revision)
                   VALUES (1, 'chat', '1', 'k', ?1, 1, ?2, 1)";
    let query = sql(app_row).unwrap().bind(&secret).bind(db::ts(now));
    query.statement().await.unwrap();
    let instance = instance_on("dev", "shop", "laravel-app", "active").await;
    db::websockets::set_target(instance, 1, now).await.unwrap();
    db::fail_role_removal("reverb", "websocket", now)
        .await
        .unwrap();
    // The target of a move that failed, and whose Instances did not all come back: its role never was active. Its Reverb answered.
    node("target", 13, &[]).await;
    sql(host).unwrap().statement().await.unwrap();
    db::set_role("target", "websocket", "pending", now)
        .await
        .unwrap();
    let answered = NodeRecord {
        node: "target".into(),
        address: "10.44.0.13".into(),
        ..listener.clone()
    };
    db::websockets::record_node(&answered).await.unwrap();
    db::fail_role_removal("target", "websocket", now)
        .await
        .unwrap();
    // A listener on record, and no role.
    node("listens", 14, &[]).await;
    let other = NodeRecord {
        node: "listens".into(),
        address: "10.44.0.14".into(),
        ..listener.clone()
    };
    db::websockets::record_node(&other).await.unwrap();
    let web = db::websockets::Side::Web;
    let bind =
        async |binding: &Binding| db::websockets::bind(instance, web, binding).await.unwrap();
    bind(&Binding::Unresolved).await;
    let unresolved = async |name: &str| derived(&state, name).await.unresolved;
    let may_listen = ["reverb", "next", "target", "listens"];
    let side = UnresolvedListener {
        instance_id: instance,
        side: "web".into(),
        consumer: "dev".into(),
        running: false,
    };
    for node in may_listen {
        assert_eq!(
            unresolved(node).await,
            std::slice::from_ref(&side),
            "{node}"
        );
    }
    assert_eq!(unresolved("dev").await, []);
    let admits = async |name: &str| only(open(&state, name).await, "reverb");
    assert_eq!(
        (admits("reverb").await, admits("next").await),
        (vec![], vec![])
    );
    bind(&Binding::To("reverb".into())).await;
    for node in may_listen {
        assert_eq!(unresolved(node).await, [], "{node}");
    }
    let admitted = pairs(&[("reverb-8443-tcp-wireguard", "dev")]);
    // It keeps the one it was given. That its next change would give it the active one opens nothing there.
    let former = (admitted.clone(), vec![]);
    assert_eq!((admits("reverb").await, admits("next").await), former);
    // Also when it has another one for certain and no record tells which.
    bind(&Binding::Unresolved).await;
    assert_eq!(unresolved("reverb").await.len(), 1);
    assert_eq!((admits("reverb").await, admits("next").await), former);
    bind(&Binding::To("reverb".into())).await;
    // An order that failed may have given it another one. The one on record keeps its consumer meanwhile.
    let doubt = async |binding: &Binding| {
        db::websockets::doubt(instance, web, binding).await.unwrap();
        unresolved("reverb").await.len()
    };
    assert_eq!(doubt(&Binding::To("reverb".into())).await, 0);
    assert_eq!(doubt(&Binding::To("next".into())).await, 1);
    assert_eq!(
        (admits("reverb").await, admits("next").await),
        (admitted.clone(), vec![])
    );
    // Another Instance on that node uses the active one for certain, so the node gets in there.
    let second = instance_on("dev", "blog", "laravel-app", "active").await;
    db::websockets::set_target(second, 1, now).await.unwrap();
    db::websockets::bind(second, web, &Binding::To("next".into()))
        .await
        .unwrap();
    assert_eq!(
        (admits("reverb").await, admits("next").await),
        (admitted.clone(), admitted.clone())
    );
    db::websockets::delete_target(second, 1).await.unwrap();
    assert_eq!(admits("next").await, []);
    // The change that surely gave it the active one settles it, and lets go of the former.
    bind(&Binding::To("next".into())).await;
    assert_eq!(
        (admits("reverb").await, admits("next").await),
        (vec![], admitted)
    );
    assert_eq!(unresolved("reverb").await, []);
    // One that surely stayed on the target shows that Reverb runs there, whatever became of the role.
    let admitted = pairs(&[("reverb-8443-tcp-wireguard", "dev")]);
    bind(&Binding::To("target".into())).await;
    assert_eq!(
        (admits("target").await, admits("next").await),
        (admitted, vec![])
    );
}

/// The paths of a side in doubt go with the doubt alone: when it is certain again, when its Instance goes, and when the only order
/// that raised it never started. The order back does not take back the doubt of the one before it.
#[laravel::test(app = app)]
async fn the_paths_of_an_unresolved_side_go_with_its_doubt(app: Application) {
    use crate::db::websockets::{Side, bind, doubt_keeping, is_unresolved};
    use crate::operations;

    let state = crate::testing::state(&app).await;
    node("old", 10, &["websocket"]).await;
    node("next", 11, &["websocket"]).await;
    node("dev", 12, &[]).await;
    let host = "UPDATE nodes SET host = wireguard_ip WHERE wireguard_ip IS NOT NULL";
    sql(host).unwrap().statement().await.unwrap();
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    let (old, next) = (Binding::To("old".into()), Binding::To("next".into()));
    let side = Side::Worker;
    let admits = async || {
        let on = async |name: &str| only(open(&state, name).await, "reverb").len();
        (on("old").await, on("next").await)
    };
    let kept = async || held_paths::list().await.unwrap().len();
    let moves = async |back: bool, answered: bool| {
        bind(id, side, &old).await.unwrap();
        let (old, next) = (old.clone(), next.clone());
        let op = operations::record("old", "proof.moves", json!({})).await;
        let state = AppState::clone(&state);
        let ran = operations::run_and_wait(&state, op.unwrap(), move |state| async move {
            let records = Records::load(&state, None).await?;
            let way = |node| records.listener_way("dev", records.node(node).unwrap());
            let ways: Vec<_> = ["old", "next"].into_iter().filter_map(way).collect();
            assert_eq!(ways.len(), 2);
            let there = doubt_keeping(id, side, &next, &ways).await.unwrap();
            if back {
                let back = doubt_keeping(id, side, &old, &ways[..1]).await.unwrap();
                back.take_back(id, side).await.unwrap();
            }
            if !answered {
                there.take_back(id, side).await.unwrap();
            }
            Ok(json!({}))
        });
        assert_eq!(ran.await.unwrap().status, db::Status::Succeeded);
    };
    // It never started, so the side has what it had.
    moves(false, false).await;
    assert_eq!(
        (kept().await, is_unresolved(id, side).await.unwrap()),
        (0, false)
    );
    // The order there may have been carried out, and the one back never started.
    moves(true, true).await;
    assert_eq!(
        (kept().await, is_unresolved(id, side).await.unwrap()),
        (2, true)
    );
    assert_eq!(admits().await, (1, 1));
    // What is certain about the other side says nothing about this one.
    bind(id, Side::Web, &old).await.unwrap();
    bind(id, side, &Binding::Unresolved).await.unwrap();
    // A container that takes its place does not tell either.
    db::websockets::replaced(id, side).await.unwrap();
    assert_eq!((kept().await, admits().await), (2, (1, 1)));
    bind(id, side, &next).await.unwrap();
    assert_eq!(
        (kept().await, is_unresolved(id, side).await.unwrap()),
        (0, false)
    );

    // An earlier release settles the side and knows nothing of the paths. The next start ends them.
    moves(false, true).await;
    operations::resume(&state, |_, _| None).await.unwrap();
    assert_eq!(kept().await, 2);
    let settled = "DELETE FROM websocket_unresolved_listeners";
    sql(settled).unwrap().statement().await.unwrap();
    operations::resume(&state, |_, _| None).await.unwrap();
    assert_eq!(kept().await, 0);

    // Another worker node: what is in doubt was about the former one. The web side keeps its own.
    moves(false, true).await;
    bind(id, Side::Web, &Binding::Unresolved).await.unwrap();
    let now = Utc::now();
    db::instances::set_worker_node(id, None, now).await.unwrap();
    assert_eq!(kept().await, 2, "the node is the same");
    node("spare", 13, &[]).await;
    db::instances::set_worker_node(id, Some("spare"), now)
        .await
        .unwrap();
    assert_eq!(
        (kept().await, admits().await),
        (0, (1, 0)),
        "the web side's"
    );
    assert!(!is_unresolved(id, side).await.unwrap());
    assert!(is_unresolved(id, Side::Web).await.unwrap());

    moves(false, true).await;
    assert_eq!(kept().await, 2);
    let gone = "DELETE FROM instances";
    sql(gone).unwrap().statement().await.unwrap();
    assert_eq!(kept().await, 0);
}

fn app_with_a_failing_worker() -> Application {
    crate::testing::testing_with(|state| {
        let agent = Agent::new(|_, params| match params["role"].as_str() {
            Some("worker") => Err("no answer in time".into()),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
        state.serving_node = Some(SERVING_NODE.into());
    })
}

/// The web side took the new listener and the worker's order failed, which can be before or after it took that. The worker's
/// former listener keeps it, and the side is unresolved.
#[laravel::test(app = app_with_a_failing_worker)]
async fn a_side_whose_order_failed_is_unresolved(app: Application) {
    let state = crate::testing::state(&app).await;
    for (name, last) in [("web", 10), ("worker", 11), ("old", 12), ("next", 13)] {
        connected(&state, name, last, Access::Legacy).await;
    }
    let now = Utc::now();
    let secret = db::encrypt("synthetic".to_owned()).await.unwrap();
    let app_row = "INSERT INTO websocket_apps (id, name, app_id, key, secret, credential_generation, created_at, revision)
                   VALUES (1, 'chat', '1', 'k', ?1, 1, ?2, 1)";
    let query = sql(app_row).unwrap().bind(&secret).bind(db::ts(now));
    query.statement().await.unwrap();
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    works_on(id, "worker").await;
    db::websockets::set_target(id, 1, now).await.unwrap();
    for side in [db::websockets::Side::Web, db::websockets::Side::Worker] {
        let old = Binding::To("old".into());
        db::websockets::bind(id, side, &old).await.unwrap();
    }
    let next = NodeRecord {
        node: "next".into(),
        epoch: "e".into(),
        revision: 1,
        address: "10.44.0.13".into(),
        bridge_address: None,
        applied_at: now,
    };
    db::websockets::record_node(&next).await.unwrap();
    let instance = db::instances::get(id).await.unwrap().unwrap();
    let rebound =
        crate::operations::attach::rebind_websocket(&state, &instance, &[next], "switch").await;
    assert!(rebound.is_err());
    let bound = "SELECT (SELECT name FROM nodes WHERE id = listener_node) || ' '
                 || (SELECT name FROM nodes WHERE id = worker_listener_node) FROM websocket_app_targets";
    let bound = sql(bound).unwrap().scalar::<String>().await.unwrap();
    assert_eq!(bound.as_deref(), Some("next old"));
    let unresolved = db::websockets::unresolved_listeners().await.unwrap();
    let sides = unresolved
        .iter()
        .map(|u| (u.side.as_str(), u.consumer.as_str()));
    assert_eq!(sides.collect::<Vec<_>>(), [("worker", "worker")]);
}

/// The LAN address of a server or a Process is only one while its node has it. Without it, or with another one, the nodes that
/// attached it over the LAN get in nowhere, and never over WireGuard, where something else may answer on that port.
#[laravel::test(app = app)]
async fn a_lan_attachment_opens_nothing_once_its_address_is_gone(app: Application) {
    let state = crate::testing::state(&app).await;
    for (name, last) in [("data", 10), ("dev", 11), ("other", 12)] {
        node(name, last, &[]).await;
        lan(name, last).await;
    }
    let shared = database("data", 5432, "10.44.0.10", Some("192.168.6.10")).await;
    let instance = instance_on("dev", "shop", "laravel-app", "active").await;
    let now = Utc::now();
    let over_lan = ddb::Network::Lan;
    ddb::set_target_network(instance, "DB", shared, over_lan, now)
        .await
        .unwrap();
    let search = process("data", "search", &["192.168.6.10:7700:80"]).await;
    let target = db::node_services::Target {
        id: 0,
        instance_id: instance,
        process_id: search,
        node: "data".into(),
        address: [192, 168, 6, 10].into(),
        port: 7700,
        host_env_key: "SEARCH_HOST".into(),
        port_env_key: "SEARCH_PORT".into(),
    };
    db::node_services::insert(&target).await.unwrap();
    // Something of the node's own on the same port of its other address.
    process("data", "unrelated", &["10.44.0.10:7700:80"]).await;
    let opened = async || open(&state, "data").await.into_iter().collect::<Vec<_>>();
    let on_lan = pairs(&[
        ("database-5432-tcp-lan-docker", "dev"),
        ("process-7700-tcp-lan-docker", "dev"),
    ]);
    assert_eq!(opened().await, on_lan);
    let moves = async |address: Option<[u8; 4]>| {
        let address = address.map(Into::into);
        db::node_settings::set_lan_ip("data", address)
            .await
            .unwrap();
    };
    for gone in [None, Some([192, 168, 6, 20])] {
        moves(gone).await;
        assert_eq!(opened().await, [], "{gone:?}");
    }
    moves(Some([192, 168, 6, 10])).await;
    assert_eq!(opened().await, on_lan);
    // One attached over WireGuard stays as it is without a LAN.
    let blog = instance_on("other", "blog", "laravel-app", "active").await;
    ddb::set_target(blog, "DB", shared, now).await.unwrap();
    moves(None).await;
    let over_wireguard = [("database-5432-tcp-wireguard-docker", "other")];
    assert_eq!(opened().await, pairs(&over_wireguard));
}

/// The web side of a split Instance shares the LAN of a database server and a Process, and its worker is in another Cluster. The
/// address of the worker is another node's on that LAN, so it is in no source set. On WireGuard both sides get in.
#[laravel::test(app = app)]
async fn a_worker_in_another_cluster_is_not_admitted_by_its_lan_address(app: Application) {
    let state = crate::testing::state(&app).await;
    let now = Utc::now();
    let mut clusters = Vec::new();
    for name in ["one", "two"] {
        let fields = Fields {
            name: name.into(),
            tld: Some(name.into()),
        };
        clusters.push(db::clusters::insert(&fields, now).await.unwrap());
    }
    for (name, last, address, cluster) in [
        ("data", 10, 10, Some(0)),
        ("web", 11, 11, Some(0)),
        ("unrelated", 12, 20, Some(0)),
        ("near", 13, 21, Some(0)),
        ("far", 14, 20, Some(1)),
        ("apart", 17, 23, Some(1)),
        ("outside", 15, 20, None),
        ("alone", 16, 22, None),
    ] {
        node(name, last, &[]).await;
        lan(name, address).await;
        if let Some(cluster) = cluster {
            db::clusters::add_member(clusters[cluster], name, now)
                .await
                .unwrap();
        }
    }
    let shared = database("data", 5432, "10.44.0.10", Some("192.168.6.10")).await;
    let split = instance_on("web", "shop", "laravel-app", "active").await;
    let search = process(
        "data",
        "search",
        &["192.168.6.10:7700:80", "10.44.0.10:7701:80"],
    )
    .await;
    let attach = async |network, address: [u8; 4], port| {
        ddb::set_target_network(split, "DB", shared, network, now)
            .await
            .unwrap();
        let target = db::node_services::Target {
            id: 0,
            instance_id: split,
            process_id: search,
            node: "data".into(),
            address: address.into(),
            port,
            host_env_key: "SEARCH_HOST".into(),
            port_env_key: "SEARCH_PORT".into(),
        };
        db::node_services::insert(&target).await.unwrap().id
    };
    // The members of the source set of each port.
    let members = async || {
        let derived = derived(&state, "data").await;
        let sets = derived.source_sets();
        let of = |exposure: &Exposure| match &exposure.source {
            Source::Set(set) => sets[set].iter().map(ToString::to_string).collect(),
            other => panic!("{other:?}"),
        };
        let all = derived.exposures.iter();
        all.map(|declared| (declared.exposure.name.clone(), of(&declared.exposure)))
            .collect::<Vec<(String, Vec<String>)>>()
    };
    let both = |[database, process]: [&str; 2], who: &[&str]| {
        let who: Vec<String> = who.iter().map(|address| (*address).to_owned()).collect();
        vec![
            (database.to_owned(), who.clone()),
            (process.to_owned(), who),
        ]
    };
    let on_lan = [
        "database-5432-tcp-lan-docker",
        "process-7700-tcp-lan-docker",
    ];
    let attached = attach(ddb::Network::Lan, [192, 168, 6, 10], 7700).await;
    let web = "192.168.6.11";
    for (worker, admitted) in [
        ("far", &[web][..]),
        // Nobody has its address there today, and the next node to come can.
        ("apart", &[web]),
        ("near", &[web, "192.168.6.21"]),
        // In no Cluster: on that /24, unless a member of the Cluster has the address.
        ("alone", &[web, "192.168.6.22"]),
        ("outside", &[web]),
    ] {
        works_on(split, worker).await;
        assert_eq!(members().await, both(on_lan, admitted), "{worker}");
    }
    works_on(split, "far").await;
    db::node_services::delete(split, attached).await.unwrap();
    attach(ddb::Network::Wireguard, [10, 44, 0, 10], 7701).await;
    let on_wireguard = [
        "database-5432-tcp-wireguard-docker",
        "process-7701-tcp-wireguard-docker",
    ];
    let sides = ["10.44.0.11", "10.44.0.14"];
    assert_eq!(members().await, both(on_wireguard, &sides));
}

/// An agent that takes snapshots and no exposures is told a revision again like any other, without what it would refuse.
#[laravel::test(app = app)]
async fn an_agent_without_exposures_gets_a_refused_revision_again(app: Application) {
    use orbit_proto::action::FIREWALL_APPLY;

    let state = crate::testing::state(&app).await;
    record_serving().await;
    connected(&state, "older", 10, Access::Legacy).await;
    fake::announce(&state, "older");
    let agent = state.bus.agent().unwrap();
    let sent = || {
        let mut runs = agent.runs();
        runs.retain(|run| run.kind == FIREWALL_APPLY);
        runs.into_iter()
            .map(|run| run.params["snapshot"].clone())
            .collect::<Vec<_>>()
    };
    let turns = async |state: &AppState| {
        for _ in 0..2 {
            refresh(state).await;
        }
    };
    // A turn alone sends such a node nothing new.
    turns(&state).await;
    assert_eq!(sent().len(), 0);

    agent.firewall("older", |f| f.fails = Some("firewall.apply_failed"));
    assert!(
        super::super::snapshot::deliver(&state, "older")
            .await
            .is_err()
    );
    assert_eq!(sent().len(), 1);
    // Not before its time.
    let mut patient = AppState::clone(&state);
    patient.firewall_attempts.first_wait = Duration::from_secs(3600);
    turns(&patient).await;
    assert_eq!(sent().len(), 1);

    agent.firewall("older", |f| f.fails = None);
    turns(&state).await;
    let snapshots = sent();
    assert_eq!(snapshots.len(), 2, "it took the second one");
    assert_eq!(snapshots[0], snapshots[1]);
    for member in ["access", "lan_address", "source_sets", "exposures"] {
        assert!(snapshots[1].get(member).is_none(), "{member}");
    }

    // A conflict is an operator's, for such an agent too.
    let mut ahead = agent.firewall("older", |f| f.held.clone()).unwrap();
    ahead.revision += 5;
    agent.firewall("older", |f| f.held = Some(ahead.clone()));
    reports(&state, "older").await;
    turns(&state).await;
    assert_eq!(sent().len(), 2);
}

/// One turn reads the records and asks each extension once, however many nodes it brings on.
#[laravel::test(app = app)]
async fn one_turn_asks_each_extension_once_for_all_nodes(app: Application) {
    register_fixtures();
    let state = crate::testing::state(&app).await;
    record_serving().await;
    let names = ["a", "b", "c"];
    for (name, last) in names.into_iter().zip(10..) {
        connected(&state, name, last, Access::Legacy).await;
    }
    node("laptop", 20, &[]).await;
    db::extensions::set("counter", true).await.unwrap();
    let answers = |answers: usize| {
        let mut declares = COUNTER.lock().unwrap();
        (declares.answers, declares.asked) = (answers, 0);
    };
    let asked = || COUNTER.lock().unwrap().asked;
    let revisions = async || {
        let mut out = Vec::new();
        for name in names {
            let node = db::get_node(name).await.unwrap().unwrap();
            out.push(node.firewall.wanted.map_or(0, |wanted| wanted.revision));
        }
        out
    };
    // Each time it can answer once, and fails from then on.
    answers(1);
    refresh(&state).await;
    assert_eq!((asked(), revisions().await), (1, vec![1; 3]));
    answers(1);
    let now = Utc::now();
    let former = Records::load(&state, None).await.unwrap();
    db::access::add_grant("laptop", SERVING_NODE, now)
        .await
        .unwrap();
    answers(1);
    refresh(&state).await;
    assert_eq!((asked(), revisions().await), (1, vec![2; 3]));

    // A node that a LAN change marked is that change's own: a number from these records would hide the mark.
    let mark = async |stale: i64| {
        let row = "UPDATE nodes SET firewall_stale = ?1 WHERE name = 'a'";
        let row = sql(row).unwrap().bind(stale);
        row.statement().await.unwrap();
    };
    mark(1).await;
    db::access::add_grant("b", SERVING_NODE, now).await.unwrap();
    answers(1);
    refresh(&state).await;
    assert_eq!((asked(), revisions().await), (1, vec![2, 2, 3]));
    assert!(db::get_node("a").await.unwrap().unwrap().firewall.stale);
    mark(0).await;
    db::access::remove_grant("b", SERVING_NODE).await.unwrap();
    answers(1);
    refresh(&state).await;
    assert_eq!((asked(), revisions().await), (1, vec![2, 2, 4]));

    // What a turn read before another sender numbered the node never comes after that.
    let agent = state.bus.agent().unwrap();
    let held = || agent.firewall("a", |f| f.held.clone());
    let before = held();
    super::super::snapshot::deliver_when_free(&state, "a", &former)
        .await
        .unwrap();
    assert_eq!((revisions().await, held()), (vec![2, 2, 4], before));

    // Without its answer no node is numbered.
    db::access::remove_grant("laptop", SERVING_NODE)
        .await
        .unwrap();
    answers(0);
    refresh(&state).await;
    assert_eq!((asked(), revisions().await), (1, vec![2, 2, 4]));
    answers(1);
    refresh(&state).await;
    assert_eq!((asked(), revisions().await), (1, vec![3, 3, 5]));
}

/// An earlier release that served for a while gave the node another number, without exposures. The node gets them again.
#[laravel::test(app = app)]
async fn a_number_from_an_earlier_release_carries_no_exposures(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    connected(&state, "data", 10, Access::Legacy).await;
    refresh(&state).await;
    let node = async || db::get_node("data").await.unwrap().unwrap().firewall;
    let first = node().await;
    assert!(first.exposures.is_some());
    // As that release does, it keeps the former number.
    let kept = "INSERT INTO firewall_revisions (node, revision, digest) SELECT id, firewall_revision, firewall_digest FROM nodes WHERE name = 'data'";
    sql(kept).unwrap().statement().await.unwrap();
    let number = "UPDATE nodes SET firewall_revision = firewall_revision + 1 WHERE name = 'data'";
    sql(number).unwrap().statement().await.unwrap();
    assert_eq!(node().await.exposures, None);
    refresh(&state).await;
    let after = node().await;
    assert_eq!(after.exposures, first.exposures);
    assert_eq!(
        after.wanted.unwrap().revision,
        first.wanted.unwrap().revision + 2
    );
    let agent = state.bus.agent().unwrap();
    let held = agent.firewall("data", |f| f.held.clone()).unwrap();
    assert!(!held.source_sets.is_empty());
}

/// A Cluster with these members, each a node on record.
pub(in crate::firewall) async fn cluster_of(name: &str, members: &[&str]) -> i64 {
    let fields = Fields {
        name: name.into(),
        tld: None,
    };
    let now = Utc::now();
    let cluster = db::clusters::insert(&fields, now).await.unwrap();
    for member in members {
        db::clusters::add_member(cluster, member, now)
            .await
            .unwrap();
    }
    cluster
}

pub(in crate::firewall) async fn routes_through(
    cluster: i64,
    router: &str,
    status: &str,
    retiring: Option<&str>,
    state: State,
) {
    let now = Utc::now();
    db::clusters::set_router(cluster, Some(router), Some(status), retiring, state, now)
        .await
        .unwrap();
}

pub(in crate::firewall) async fn active_route(domain: &str, node: &str, publication: &str) -> i64 {
    let id = route(domain, node, publication, Some("http://127.0.0.1:9000")).await;
    db::routes::set_status(id, "active", Utc::now())
        .await
        .unwrap();
    id
}

/// Each node, address and port that `from` may dial, or the nodes that an unknown dial can lead to and why.
fn dialled(records: &Records, from: &str, upstream: &str, restricted: bool) -> Vec<String> {
    let dials = records.dial(from, upstream, restricted).into_iter();
    let dials = dials.map(|dial| match dial {
        Dial::Recorded(way) => format!(
            "opens {} {}:{}",
            way.node,
            records.own_address(&way).unwrap(),
            way.port
        ),
        Dial::Existing(way) if way.consumer.is_none() => {
            format!("{} public:{}", way.node, way.port)
        }
        Dial::Existing(way) => format!("{} {}:{}", way.node, way.at.unwrap(), way.port),
        Dial::Unknown(UnknownDial { nodes, why, .. }) => {
            format!("unknown {}: {why}", nodes.join(","))
        }
    });
    dials.collect()
}

/// The Router replaces the whole dial of a private production name: the member's address and own port, not what the private DNS or
/// the URL says. Every other proxy dials its upstream as it is.
#[laravel::test(app = app)]
async fn a_router_dials_the_member_behind_a_production_name(app: Application) {
    let state = crate::testing::state(&app).await;
    for (name, last) in [("router", 10), ("shops", 11), ("plain", 12)] {
        node(name, last, &["app-prod"]).await;
    }
    private_names().await;
    let cluster = cluster_of("production", &["router", "shops", "plain"]).await;
    routes_through(cluster, "router", "active", None, State::Active).await;
    let settings = orbit_proto::RoleSettings {
        caddy_https_port: Some(8443),
        ..Default::default()
    };
    db::node_settings::set_settings("shops", &settings)
        .await
        .unwrap();
    for (domain, node, publication) in [
        ("shop.prod", "shops", "private"),
        ("*.wild.prod", "shops", "private"),
        ("public.prod", "shops", "public"),
        ("own.prod", "router", "private"),
    ] {
        active_route(domain, node, publication).await;
    }
    let names = ["shop.prod", "*.wild.prod", "own.prod"];
    let answer = crate::vpn_zone::ClusterAnswer {
        cluster_id: cluster,
        tld: None,
        names: names.map(str::to_owned).into(),
        router_address: [10, 44, 0, 10].into(),
    };
    db::vpn::set_cluster_answer(&answer, Utc::now())
        .await
        .unwrap();
    let records = async || Records::load(&state, None).await.unwrap();
    let shop = "https://shop.prod";
    let ported = "https://shop.prod:9443";

    let now = records().await;
    for upstream in [shop, ported] {
        let dials = dialled(&now, "router", upstream, false);
        assert_eq!(dials, ["shops 10.44.0.11:8443"], "{upstream}");
        // Any other node, and a restricted proxy, goes where the private DNS says: to the Router, which is itself for one.
        assert_eq!(dialled(&now, "router", upstream, true), [""; 0]);
    }
    for restricted in [false, true] {
        let dials = |upstream| dialled(&now, "plain", upstream, restricted);
        assert_eq!(dials(shop), ["router 10.44.0.10:443"]);
        assert_eq!(dials(ported), ["router 10.44.0.10:9443"]);
    }
    for own in [
        "http://shop.prod",
        "https://a.wild.prod",
        "https://own.prod",
    ] {
        assert_eq!(dialled(&now, "router", own, false), [""; 0], "{own}");
    }
    for outside in ["https://public.prod", "https://unknown.prod"] {
        assert_eq!(dialled(&now, "router", outside, false), [""; 0]);
    }
    // The LAN counts only when both have an address there.
    lan("shops", 40).await;
    let one = dialled(&records().await, "router", shop, false);
    assert_eq!(one, ["shops 10.44.0.11:8443"]);
    lan("router", 30).await;
    let both = records().await;
    assert_eq!(
        dialled(&both, "router", shop, false),
        ["shops 192.168.6.40:8443"]
    );
    // The record of the member's Cluster admits that dial, and none of the Router on a port of the URL.
    let dials = both.dial("router", ported, false);
    let [Dial::Existing(way)] = dials.as_slice() else {
        panic!("no routed dial: {dials:?}")
    };
    assert!(both.opens(way) && both.sources(way).is_ok());
}

/// While a record cannot say what the Router's Caddy holds, every node it can name counts.
#[laravel::test(app = app)]
async fn a_router_that_may_hold_another_configuration_has_no_known_dial(app: Application) {
    let state = crate::testing::state(&app).await;
    for (name, last) in [("router", 10), ("shops", 11), ("former", 12), ("far", 13)] {
        node(name, last, &["app-prod"]).await;
    }
    let cluster = cluster_of("production", &["router", "shops", "former"]).await;
    let stable = async || routes_through(cluster, "router", "active", None, State::Active).await;
    stable().await;
    let shop = active_route("shop.prod", "shops", "private").await;
    let now = Utc::now();
    let dials = async |from: &str, upstream: &str| {
        let records = Records::load(&state, None).await.unwrap();
        dialled(&records, from, upstream, false).join(" ")
    };
    let known = "shops 10.44.0.11:443";
    let unknown = async |from: &str, nodes: &str, why: &str| {
        let found = dials(from, "https://shop.prod").await;
        assert!(found.starts_with(&format!("unknown {nodes}:")), "{found}");
        assert!(found.contains(why), "{found}");
        // Only a private production name is any concern of that configuration.
        assert_eq!(dials(from, "https://shop.example.test").await, "");
    };
    assert_eq!(dials("router", "https://shop.prod").await, known);

    for (status, retiring) in [
        ("staging", None),
        ("activating", None),
        ("active", Some("former")),
    ] {
        routes_through(cluster, "router", status, retiring, State::Active).await;
        unknown("router", "former,shops", "changing its Router").await;
        if retiring.is_some() {
            unknown("former", "router,shops", "changing its Router").await;
        }
    }
    stable().await;

    for status in ["pending", "removing"] {
        db::routes::set_status(shop, status, now).await.unwrap();
        unknown("router", "former,shops", "the Route of shop.prod").await;
    }
    db::routes::set_status(shop, "active", now).await.unwrap();

    let new = Some("192.168.6.40");
    db::clusters::record_lan_refresh(cluster, "shops", None, new, None, now)
        .await
        .unwrap();
    unknown("router", "former,shops", "address of node shops").await;
    db::clusters::finish_lan_refresh("shops").await.unwrap();
    db::clusters::record_router_lan_change(cluster, "router", None, new, now)
        .await
        .unwrap();
    unknown("router", "former,shops", "address of node router").await;
    db::clusters::finish_router_lan_change(cluster)
        .await
        .unwrap();
    assert_eq!(dials("router", "https://shop.prod").await, known);

    // One that it keeps from a former Cluster, or from before its own became inactive, can name any node, for any such name.
    let held = "may hold an earlier Cluster configuration";
    db::clusters::record_departure(cluster, "far", now)
        .await
        .unwrap();
    unknown("far", "former,hub-host,router,shops", held).await;
    let gone = dials("far", "https://gone.prod").await;
    assert!(gone.contains(held), "{gone}");
    routes_through(cluster, "router", "active", None, State::Inactive).await;
    unknown("router", "far,former,hub-host,shops", held).await;
    // It is over once the node holds what the records give.
    let records = Records::load(&state, None).await.unwrap();
    let records = records.with_current_config("router");
    let left = dialled(&records, "router", "https://gone.prod", false);
    assert_eq!(left, [""; 0]);
}

/// A LAN address is one node's alone only within a Cluster, whichever of the nodes was recorded first.
#[laravel::test(app = app)]
async fn a_proxy_dials_a_shared_lan_address_in_its_own_cluster(app: Application) {
    let state = crate::testing::state(&app).await;
    for (cluster, last) in [("one", 10), ("two", 20)] {
        // The backend of one Cluster comes before its proxy, that of the other after it.
        let [proxy, backend] = ["proxy", "backend"].map(|name| format!("{name}-{cluster}"));
        for (name, last, address) in [(&proxy, last, 30), (&backend, last + 1, 40)] {
            node(name, last, &[]).await;
            lan(name, address).await;
        }
        cluster_of(cluster, &[&proxy, &backend]).await;
    }
    for (name, last) in [("outside", 30), ("distant", 31)] {
        node(name, last, &[]).await;
    }
    lan("outside", 50).await;
    // Something answers on one of them alone. That says nothing about which of them is dialled.
    process("backend-one", "one", &["192.168.6.40:3000:80"]).await;
    let records = Records::load(&state, None).await.unwrap();
    let dials = |from: &str| dialled(&records, from, "http://192.168.6.40:3000", false);
    assert_eq!(dials("proxy-one"), ["opens backend-one 192.168.6.40:3000"]);
    assert_eq!(dials("proxy-two"), ["backend-two 192.168.6.40:3000"]);
    let both = [
        "backend-one 192.168.6.40:3000",
        "backend-two 192.168.6.40:3000",
    ];
    for outside in ["outside", "distant"] {
        assert_eq!(dials(outside), both, "{outside}");
    }
    assert_eq!(dials("backend-one"), [""; 0]);

    // Only another Cluster has a node there: on this LAN it is somebody the Hub does not know.
    db::node_settings::set_lan_ip("backend-two", None)
        .await
        .unwrap();
    let records = Records::load(&state, None).await.unwrap();
    let left = dialled(&records, "proxy-two", "http://192.168.6.40:3000", false);
    assert_eq!(left, [""; 0]);
}

/// What an upstream names, as the node that dials it resolves it.
#[laravel::test(app = app)]
async fn an_upstream_leads_where_its_own_node_resolves_it(app: Application) {
    let state = crate::testing::state(&app).await;
    record_serving().await;
    for (name, last) in [("proxy", 10), ("data", 11), ("other", 12)] {
        node(name, last, &[]).await;
    }
    let bare = db::insert_node("bare", "203.0.113.9", &[], Utc::now()).await;
    bare.unwrap();
    db::insert_node("silent", "silent.example.test", &[], Utc::now())
        .await
        .unwrap();
    process("data", "panel", &["10.44.0.11:3000:80"]).await;
    active_route("named.internal.test", "data", "private").await;
    active_route("lost.internal.test", "bare", "private").await;
    private_names().await;
    for (name, address, requester) in [
        ("split.internal.test", "10.44.0.12", ""),
        ("split.internal.test", "10.44.0.11", "proxy"),
        ("here.internal.test", "127.0.0.1", ""),
        ("away.internal.test", "198.51.100.7", ""),
    ] {
        sql("INSERT INTO private_dns_records (kind, name, address, requester) VALUES ('record', ?1, ?2, ?3)")
            .unwrap()
            .bind(name)
            .bind(address)
            .bind(requester)
            .statement()
            .await
            .unwrap();
    }
    let records = Records::load(&state, None).await.unwrap();
    let dials = |upstream: &str| dialled(&records, "proxy", upstream, false);
    for recorded in [
        "http://10.44.0.11:3000",
        "http://[::ffff:a2c:b]:3000",
        "http://Data.fleet.test:3000",
        "http://named.internal.test:3000",
        "http://split.internal.test:3000",
    ] {
        assert_eq!(
            dials(recorded),
            ["opens data 10.44.0.11:3000"],
            "{recorded}"
        );
    }
    assert_eq!(dials("http://data.fleet.test"), ["data 10.44.0.11:80"]);
    assert_eq!(dials("https://data.fleet.test"), ["data 10.44.0.11:443"]);
    // The node itself, and what is no node of the fleet.
    for free in [
        "http://127.0.0.1:3000",
        "http://127.9.9.9:3000",
        "http://0.0.0.0:3000",
        "http://[::1]:3000",
        "http://localhost:3000",
        "http://here.internal.test:3000",
        "http://10.44.0.10:3000",
        "http://proxy.fleet.test:3000",
        "http://198.51.100.7:3000",
        "http://[2001:db8::7]:3000",
        "http://away.internal.test:3000",
        "http://unknown.fleet.test:3000",
        "https://shop.example.test",
        "https://unknown.prod",
    ] {
        assert_eq!(dials(free), [""; 0], "{free}");
    }
    // A name of the fleet that is answered nowhere, and the public address or name of a node.
    for (lost, node) in [
        ("https://lost.internal.test", "bare"),
        ("http://bare.fleet.test:3000", "bare"),
        ("http://x.silent.fleet.test:3000", "silent"),
    ] {
        let found = dials(lost).join(" ");
        assert!(found.starts_with(&format!("unknown {node}:")), "{found}");
    }
    assert_eq!(dials("http://203.0.113.9:3000"), ["bare public:3000"]);
    assert_eq!(dials("https://silent.example.test"), ["silent public:443"]);
}

/// A Router that may still hold an earlier configuration is no holder of the fleet Mailpit. Its record opens nothing, except the
/// way that a site of its own still takes to a strict node which left the Cluster.
#[laravel::test(app = app)]
async fn a_kept_router_configuration_opens_only_the_way_of_its_own_sites(app: Application) {
    let state = crate::testing::state(&app).await;
    for (name, last) in [("router", 10), ("former", 11), ("member", 12)] {
        node(name, last, &["app-prod"]).await;
        lan(name, last).await;
    }
    let cluster = cluster_of("production", &["router", "member"]).await;
    routes_through(cluster, "router", "active", None, State::Active).await;
    active_route("shop.prod", "former", "private").await;
    let over_lan = async || {
        let web = only(open(&state, "former").await, "web").into_iter();
        web.filter(|(name, _)| name == "web-443-tcp-lan")
            .map(|(_, who)| who)
            .collect::<Vec<_>>()
    };
    let now = chrono::Utc::now();
    db::clusters::router_pending(cluster, "router", now)
        .await
        .unwrap();
    db::clusters::router_pending(cluster, "former", now)
        .await
        .unwrap();
    let strict = async |access| db::firewall::set_access("former", access).await.unwrap();
    strict(Access::Strict).await;
    assert_eq!(over_lan().await, [""; 0]);
    assert_eq!(db::clusters::departing_mail_holders().await.unwrap(), []);
    assert_eq!(db::clusters::departing_nodes().await.unwrap().len(), 2);

    let site = active_route("live.example.test", "router", "public").await;
    db::sql("UPDATE routes SET upstream = 'https://shop.prod' WHERE id = ?1")
        .unwrap()
        .bind(site)
        .statement()
        .await
        .unwrap();
    assert_eq!(over_lan().await, ["router"]);
    let given = derived(&state, "former").await;
    // A node with legacy access keeps the firewall it has. What strict access would give it is the same all the same.
    strict(Access::Legacy).await;
    assert_eq!(over_lan().await, [""; 0]);
    let as_if = async || {
        let records = Records::load(&state, None).await.unwrap();
        let as_if = records.derive_strict("former").unwrap();
        let former = records.node("former").unwrap();
        assert_eq!(former.firewall.access, Access::Legacy);
        (as_if, records.derive(former))
    };
    let (strictly, now_held) = as_if().await;
    assert_eq!(strictly, given);
    assert_ne!(strictly, now_held);
    db::clusters::router_settled(cluster, "router")
        .await
        .unwrap();
    let (strictly, now_held) = as_if().await;
    assert_eq!(strictly, now_held);
    strict(Access::Strict).await;
    assert_eq!(over_lan().await, [""; 0]);

    // A node that owes its access rule is no Router, whatever its sites proxy to: nothing opens for it, nobody doubts where it
    // dials, and no other record of it begins or ends with that one.
    for node in ["router", "former"] {
        db::clusters::rule_owed(cluster, node, now).await.unwrap();
    }
    assert_eq!(over_lan().await, [""; 0]);
    let records = Records::load(&state, None).await.unwrap();
    assert!(!records.is_pending("router"));
    assert!(db::clusters::departures("router").await.unwrap().is_empty());
    let routers = db::clusters::departing_nodes().await.unwrap();
    assert_eq!(routers, [("former".to_owned(), cluster)]);
    let owed = db::clusters::owed_rules().await.unwrap();
    let both = ["former", "router"].map(|node| (node.to_owned(), cluster));
    assert_eq!(owed, both);
    db::clusters::rule_confirmed(cluster, "former")
        .await
        .unwrap();
    assert_eq!(db::clusters::departing_nodes().await.unwrap(), routers);

    // That a node is closed is no more than a memory: nothing is due for it, it opens nothing, and it is this Cluster's alone.
    let owed = db::clusters::owed_rules().await.unwrap();
    let closed = async |id| db::clusters::is_site_closed(id, "former").await.unwrap();
    assert!(!closed(cluster).await);
    db::clusters::site_closed(cluster, "former", now)
        .await
        .unwrap();
    db::clusters::rule_confirmed(cluster, "former")
        .await
        .unwrap();
    assert!(closed(cluster).await && !closed(cluster + 1).await);
    assert!(
        !db::clusters::is_site_closed(cluster, "router")
            .await
            .unwrap()
    );
    assert_eq!(db::clusters::owed_rules().await.unwrap(), owed);
    assert_eq!(db::clusters::departing_nodes().await.unwrap(), routers);
    assert_eq!(over_lan().await, [""; 0]);
    db::clusters::site_opened(cluster, "former").await.unwrap();
    assert!(!closed(cluster).await);
    assert_eq!(db::clusters::departing_nodes().await.unwrap(), routers);

    // The holder of the fleet Mailpit is the one that a Router still brings visitors, and only while it is no member.
    db::sql("UPDATE routes SET fleet_mailpit = 1 WHERE domain = 'shop.prod'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let holders = db::clusters::departing_mail_holders().await.unwrap();
    assert_eq!(holders, [("former".to_owned(), cluster)]);
    assert_eq!(over_lan().await, ["router"]);
    db::clusters::add_member(cluster, "former", now)
        .await
        .unwrap();
    assert_eq!(db::clusters::departing_mail_holders().await.unwrap(), []);
}
