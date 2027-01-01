use super::cloudflare::{Refused, only_zone};
use super::fake::{Record, World};
use super::*;

const TOKEN: &str = "synthetic-dns-token";
const DOMAIN: &str = "tool.example.com";

async fn zone() -> Zone {
    Zone {
        zone: "example.com".into(),
        provider: "cloudflare".into(),
        zone_id: "zone1".into(),
        token: db::encrypt(TOKEN.to_owned()).await.unwrap(),
        updated_at: Utc::now(),
    }
}

fn record(name: &str, comment: Option<&str>) -> Record {
    Record {
        name: name.into(),
        content: "\"kept\"".into(),
        comment: comment.map(Into::into),
    }
}

#[laravel::test(app = crate::testing::testing)]
async fn an_order_proves_the_name_in_dns_and_leaves_no_record(_app: laravel::Application) {
    let world = World::new(TOKEN, "example.com");
    world.serve();
    let name = "_acme-challenge.tool.example.com";
    let others = [
        ("left", record(name, Some("Orbit ACME challenge"))),
        ("theirs", record(name, None)),
        ("site", record("tool.example.com", None)),
    ];
    for (id, record) in others {
        world.inner().records.insert(id.into(), record);
    }

    let issued = order(&world.endpoints, &zone().await, DOMAIN)
        .await
        .unwrap();
    let key = KeyPair::from_pem(&issued.key).unwrap();
    check(issued.chain.clone(), &key, DOMAIN, Utc::now()).unwrap();
    assert_eq!((issued.not_after - issued.not_before).num_days(), 90);
    assert!(!format!("{issued:?}").contains("PRIVATE KEY"));
    {
        let inner = world.inner();
        // One record at the one name, and it is gone, with the one an interrupted order left. Nobody else's is touched.
        assert_eq!(inner.made.len(), 1);
        assert_eq!(inner.made[0].name, name);
        assert_eq!(inner.records.keys().collect::<Vec<_>>(), ["site", "theirs"]);
    }

    // The next order uses the same account, and its key is stored encrypted.
    let again = order(&world.endpoints, &zone().await, DOMAIN)
        .await
        .unwrap();
    assert_ne!(again.leaf_sha256, issued.leaf_sha256);
    assert_eq!(world.inner().accounts, 1);
    let stored: String = db::sql("SELECT credentials FROM acme_accounts")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
    assert!(!stored.contains("key_pkcs8") && !stored.contains(&world.endpoints.directory));
}

#[laravel::test(app = crate::testing::testing)]
async fn a_failed_order_says_why_without_the_token_and_leaves_no_record(
    _app: laravel::Application,
) {
    let world = World::new(TOKEN, "example.com");
    world.serve();
    world.inner().refuses_proofs = true;
    let error = order(&world.endpoints, &zone().await, DOMAIN)
        .await
        .unwrap_err();
    assert_eq!(error.code(), ORDER_FAILED);
    assert!(error.message().contains("No valid TXT record"), "{error}");
    assert!(world.inner().records.is_empty());

    world.inner().refuses_records = true;
    let error = order(&world.endpoints, &zone().await, DOMAIN)
        .await
        .unwrap_err();
    assert_eq!(error.code(), DNS_FAILED);
    assert!(!error.message().contains(TOKEN), "{error}");
    assert_eq!(world.inner().issued, 0);
}

#[test]
fn a_certificate_for_something_else_is_not_stored() {
    let now = Utc::now();
    let make = |names: &[&str], ends: i64| {
        let key = KeyPair::generate().unwrap();
        let names = names.iter().map(|name| (*name).to_owned());
        let mut params = CertificateParams::new(names.collect::<Vec<_>>()).unwrap();
        let time = |at: DateTime<Utc>| time::OffsetDateTime::from_unix_timestamp(at.timestamp());
        params.not_before = time(now - chrono::TimeDelta::days(90)).unwrap();
        params.not_after = time(now + chrono::TimeDelta::days(ends)).unwrap();
        (params.self_signed(&key).unwrap().pem(), key)
    };
    let (good, key) = make(&[DOMAIN], 1);
    check(good.clone(), &key, DOMAIN, now).unwrap();
    let (expired, expired_key) = make(&[DOMAIN], -1);
    let (wildcard, wildcard_key) = make(&["*.example.com"], 1);
    for (chain, key, why) in [
        (good.clone(), &expired_key, "another key"),
        (expired, &expired_key, "not valid now"),
        (wildcard, &wildcard_key, "another name"),
        (String::new(), &key, "no list"),
        (format!("{good}{}", key.serialize_pem()), &key, "no list"),
    ] {
        let error = check(chain, key, DOMAIN, now).unwrap_err();
        assert_eq!(error.code(), CERTIFICATE_INVALID);
        assert!(error.message().contains(why), "{error}");
        assert!(!error.message().contains("PRIVATE KEY"));
    }
}

#[tokio::test]
async fn a_token_is_only_taken_for_the_one_zone_it_reaches() {
    let world = World::new(TOKEN, "example.com");
    world.serve();
    let zones = |names: &[&str]| {
        let zones = names.iter().enumerate();
        zones
            .map(|(i, name)| ((*name).to_owned(), format!("zone{i}")))
            .collect::<Vec<_>>()
    };
    world.inner().tokens.extend([
        ("broad".to_owned(), zones(&["example.com", "example.org"])),
        ("other".to_owned(), zones(&["example.org"])),
        ("none".to_owned(), Vec::new()),
    ]);
    let ask =
        async |token: &str| only_zone(&world.endpoints.cloudflare, token, "example.com").await;
    assert_eq!(ask(TOKEN).await.unwrap(), "zone1");
    for token in ["broad", "other", "none"] {
        assert_eq!(ask(token).await, Err(Refused::Scope), "{token}");
    }
    let Err(Refused::Provider(why)) = ask("unknown-token").await else {
        panic!("an unknown token is refused");
    };
    assert!(!why.contains("unknown-token"), "{why}");
}

/// The same order against a real ACME server on this machine, such as Pebble. It has to accept every proof
/// (`PEBBLE_VA_ALWAYS_VALID=1`): the records are in the fake zone. `SSL_CERT_FILE` names the root of its own HTTPS.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_ACME_DIRECTORY"]
async fn a_real_acme_server_issues_what_the_hub_orders(_app: laravel::Application) {
    let directory = std::env::var("ORBIT_TEST_ACME_DIRECTORY").expect("a local ACME directory");
    assert!(
        directory.starts_with("https://localhost:"),
        "only a local server"
    );
    let world = World::new(TOKEN, "example.com");
    world.serve();
    let endpoints = Endpoints {
        directory,
        ..world.endpoints.clone()
    };
    let first = order(&endpoints, &zone().await, DOMAIN).await.unwrap();
    // Again with the stored account.
    let second = order(&endpoints, &zone().await, DOMAIN).await.unwrap();
    assert_ne!(first.leaf_sha256, second.leaf_sha256);
    assert!(world.inner().records.is_empty());
}
