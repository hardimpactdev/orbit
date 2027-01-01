use laravel::Application;
use orbit_hub_core::node_requests::{NodeRequests, test_message};
use orbit_hub_test_support::{databases::active_database, state};
use orbit_proto::seal::SealKey;

use super::*;

const PASSWORD: &str = "synthetic-hunter2";

/// Adds a server called `slug` on `node` with this `status`.
async fn add(slug: &str, driver: &str, node: &str, port: i64, status: &str) -> i64 {
    let now = Utc::now();
    let tag = if driver == "redis" { "8.1" } else { "18" };
    let id = ddb::upsert_server(slug, driver, node, tag, port, now).await;
    let id = id.unwrap().unwrap();
    ddb::root_password(id, PASSWORD).await.unwrap();
    ddb::set_server_active(id, "10.0.0.5", None, now)
        .await
        .unwrap();
    ddb::set_server_status(id, status, None, now).await.unwrap();
    id
}

/// A node learns of the active servers on itself, with the login that only its own key opens. Another node learns nothing of them.
#[laravel::test(app = crate::app::testing)]
async fn a_node_gets_the_servers_that_run_on_it_with_a_login_for_itself(app: Application) {
    let s = state(&app).await;
    let shop = active_database().await;
    let pg = ddb::get_server("pg").await.unwrap().unwrap().id;
    ddb::root_password(pg, PASSWORD).await.unwrap();
    let cache = add("cache", "redis", "db", 6379, "active").await;
    add("moving", "pgsql", "db", 5433, "transferring").await;
    add("broken", "pgsql", "db", 5434, "failed").await;
    db::insert_node("other", "10.0.0.6", &["database".into()], Utc::now())
        .await
        .unwrap();
    add("elsewhere", "pgsql", "other", 5432, "active").await;
    let now = Utc::now();
    let pending = ddb::NewDatabase {
        slug: "pending",
        driver: "pgsql",
        server_id: pg,
        database: "pending",
        locale: None,
        username: "synthetic_owner",
        password: "another-hunter2",
        acl_rules: None,
    };
    ddb::insert_database(&pending, now).await.unwrap().unwrap();
    answer_nodes(&s);
    for node in ["db", "other"] {
        db::set_nats_key(node, &format!("key of {node}"))
            .await
            .unwrap();
    }
    let ask = async |node: &str| s.asks.test_ask(ask::DATABASE_SERVERS, node, "").await;

    let refused = ask("db").await.unwrap_err();
    assert_eq!(refused.code, DENIED, "no key to seal a login to");
    let (key, others) = (SealKey::generate(), SealKey::generate());
    db::record_seal_key("db", &key.public()).await.unwrap();

    let over_bus = ask("db").await.unwrap();
    let text = String::from_utf8(over_bus.to_vec()).unwrap();
    for hidden in [
        "hunter2",
        "synthetic_owner",
        "elsewhere",
        "moving",
        "broken",
        "pending",
    ] {
        assert!(!text.contains(hidden), "{hidden}: {text}");
    }
    let told: Servers = serde_json::from_str(&text).unwrap();
    let named: Vec<_> = told
        .servers
        .iter()
        .map(|one| (one.id, &*one.slug))
        .collect();
    assert_eq!(named, [(cache, "cache"), (pg, "pg")]);
    assert!(told.servers[0].databases.is_empty());
    let own = wire::Database {
        id: shop,
        name: "shop".into(),
    };
    assert_eq!(told.servers[1].databases, [own]);
    assert_eq!(
        (told.servers[1].port, &*told.servers[1].driver),
        (5432, "pgsql")
    );
    for server in &told.servers {
        let opened = key.open_sealed(&server.sealed_password).unwrap();
        assert_eq!(opened, PASSWORD.as_bytes());
        assert!(others.open_sealed(&server.sealed_password).is_err());
    }

    // Over NATS a node asks on its own subject, and who asks as nobody gets no answer.
    let wire = db::node_wire::token("db").await.unwrap().unwrap();
    let message = |node: &str| {
        let subject = wire::subject(&s.subject_prefix, node);
        test_message(subject, Some(&format!("_INBOX.{node}.abc")), Vec::new())
    };
    let pattern = wire::subject(&s.subject_prefix, "*");
    let messages = [message("stranger"), message(&wire)];
    let mut requests = NodeRequests::fixture(&s.nats, pattern, messages);
    assert_eq!(requests.next().await.unwrap().node, "db");
    assert!(requests.next().await.is_none());
    assert!(ask("stranger").await.is_err());
}
