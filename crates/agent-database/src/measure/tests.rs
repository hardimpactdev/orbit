use std::net::TcpListener;

use orbit_docker::reconcile as docker;
use orbit_docker::{ContainerMeta, Spec};
use serde_json::json;
use sqlx::AssertSqlSafe;

use super::*;
use crate::proof::{self, Throwaway, init_server, inspect, restart};
use crate::server as database;
use crate::{Settings, create};

fn sums(times: &[f64]) -> Sums {
    Sums {
        calls: times.len() as i64,
        total: times.iter().sum(),
        squares: times.iter().map(|time| time * time).sum(),
        longest: times.iter().copied().fold(0.0, f64::max),
    }
}

fn slow_in(before: &[f64], since: &[f64]) -> u64 {
    sums(&[before, since].concat()).slow_since(&sums(before))
}

/// PostgreSQL keeps only sums of a statement. They say of every call whether it was slow as far as that is certain, and never more.
#[test]
fn slow_calls_follow_from_the_sums_of_a_statement() {
    let quick = vec![2.0; 5000];
    let with_quick = |slow: &[f64]| [&quick[..], slow].concat();
    for (name, before, since, slow) in [
        ("none", vec![1500.0], vec![], 0),
        ("a slow one", vec![], vec![1500.0], 1),
        ("exactly a second", vec![1500.0], vec![1000.0], 1),
        ("just below", vec![1500.0], vec![999.9], 0),
        ("another slow one", vec![1500.0, 2000.0], vec![1200.0], 1),
        ("a quick one after a slow one", vec![1500.0], vec![20.0], 0),
        ("the first slow one", vec![900.0], vec![1500.0], 1),
        ("one of two", vec![1500.0], vec![900.0, 1500.0], 1),
        (
            "one of two, the longest so far",
            vec![950.0],
            vec![900.0, 1500.0],
            1,
        ),
        ("one of three", vec![1500.0], vec![900.0, 900.0, 1500.0], 1),
        (
            "one and uneven quick ones",
            vec![1500.0],
            vec![1.0, 300.0, 1500.0],
            1,
        ),
        ("both of two", vec![1500.0], vec![1100.0, 1400.0], 2),
        ("five slow ones", vec![1500.0], vec![1400.0; 5], 5),
        ("five that grow", vec![900.0], vec![1400.0; 5], 5),
        (
            // One of 1500 and others below a second have the same sums.
            "two among quick ones, of which one is certain",
            vec![1500.0],
            [vec![1.0; 40], vec![1100.0; 2]].concat(),
            1,
        ),
        ("many quick ones together", vec![1500.0], vec![400.0; 30], 0),
        (
            "one among quick ones",
            with_quick(&[]),
            with_quick(&[1500.0]),
            1,
        ),
        // Many quick ones hide a few slow ones in the sums, and no number is made up for these.
        (
            "slow ones that the sums hide",
            with_quick(&[3000.0]),
            with_quick(&[1500.0; 3]),
            0,
        ),
        // The sums hide it. The longest call so far does not.
        (
            "the longest so far among middling ones",
            vec![1100.0],
            [vec![900.0; 40], vec![1900.0]].concat(),
            1,
        ),
    ] {
        assert_eq!(slow_in(&before, &since), slow, "{name}");
    }
}

/// Whatever the calls took, no more are counted than were slow, and one or two are counted exactly.
#[test]
fn no_slow_call_is_made_up() {
    let times = [1.0, 300.0, 700.0, 990.0, 1000.0, 1010.0, 1500.0, 4000.0];
    let slow = |calls: &[f64]| calls.iter().filter(|time| **time >= 1000.0).count() as u64;
    for before in [
        vec![],
        vec![5.0; 3],
        vec![990.0],
        vec![1200.0],
        vec![700.0, 9000.0],
    ] {
        for a in times {
            assert_eq!(slow_in(&before, &[a]), slow(&[a]), "{before:?} {a}");
            for b in times {
                let two = [a, b];
                assert_eq!(slow_in(&before, &two), slow(&two), "{before:?} {two:?}");
                for c in times {
                    for more in [
                        vec![a, b, c],
                        vec![a, a, b, c, c],
                        [vec![a; 20], vec![b, c]].concat(),
                    ] {
                        let (found, were) = (slow_in(&before, &more), slow(&more));
                        assert!(found <= were, "{before:?} {more:?}: {found} of {were}");
                    }
                }
            }
        }
    }
}

fn statement(database: &str, times: &[f64], since: Option<f64>) -> Statement {
    (database.into(), sums(times), since)
}

/// A statement that the last look did not see was never slow before, or is new. Without a look before nothing is new.
#[test]
fn a_statement_counts_from_the_look_that_saw_it_last() {
    let at = |statements: &[(&str, &[f64])]| Seen::Pgsql {
        quick: BTreeMap::new(),
        at: 100.0,
        statements: statements
            .iter()
            .map(|(id, times)| ((*id).to_owned(), sums(times)))
            .collect(),
    };
    let new = |own: Statement, seen: Option<&Seen>| {
        let found = pg_new(BTreeMap::from([("1:5:t:9".into(), own)]), seen, 160.0);
        found.new.get("shop").copied().unwrap_or(0)
    };
    let own = at(&[("1:5:t:9", &[1500.0])]);
    let other = at(&[("1:5:t:8", &[1500.0])]);
    for (name, times, since, seen, slow) in [
        ("first look", vec![1500.0], Some(50.0), None, 0),
        ("nothing new", vec![1500.0], Some(50.0), Some(&own), 0),
        ("one more", vec![1500.0, 1600.0], Some(50.0), Some(&own), 1),
        (
            "a new statement",
            vec![1500.0, 1600.0],
            Some(120.0),
            Some(&other),
            2,
        ),
        // An agent that started again does not know what it took before.
        (
            "never slow before",
            [vec![900.0; 900], vec![1500.0]].concat(),
            Some(50.0),
            Some(&other),
            1,
        ),
        (
            "still not slow",
            vec![900.0; 2],
            Some(50.0),
            Some(&other),
            0,
        ),
        (
            "reset since",
            vec![1500.0, 1600.0],
            Some(120.0),
            Some(&own),
            2,
        ),
        (
            "a server before version 17",
            vec![1500.0, 1600.0],
            None,
            Some(&own),
            1,
        ),
    ] {
        let found = new(statement("shop", &times, since), seen);
        assert_eq!(found, slow, "{name}");
    }
}

/// MySQL tells what was slow in each database, and in all. What is in no database for it is told apart, and counts once whatever ends
/// between the two counts.
#[test]
fn mysql_counts_what_each_database_has_more_than_before() {
    let of = |all: &[(&str, u64)]| -> BTreeMap<String, u64> {
        all.iter().map(|(name, n)| ((*name).into(), *n)).collect()
    };
    let first = my_new(of(&[("shop", 4), ("blog", 7)]), 13, None);
    assert_eq!((first.new, first.unplaced), (of(&[]), false));
    let mut seen = first.seen;
    let mut next = |databases: &[(&str, u64)], all| {
        let slow = my_new(of(databases), all, Some(&seen));
        seen = slow.seen.clone();
        (slow.new, slow.unplaced)
    };
    let now = [("shop", 6), ("blog", 7), ("new", 1), (MY_OWN, 1)];
    assert_eq!(next(&now, 17), (of(&[("shop", 2), ("new", 1)]), false));
    // A prepared one.
    assert_eq!(next(&now, 18), (of(&[("", 1)]), true));
    assert_eq!(next(&now, 18), (of(&[]), false));
    // One of the shop that ended after all were counted.
    let now = [("shop", 7), ("blog", 7), ("new", 1), (MY_OWN, 1)];
    assert_eq!(next(&now, 18), (of(&[("shop", 1)]), false));
    assert_eq!(next(&now, 19), (of(&[]), false));
    // It started again meanwhile.
    assert_eq!(next(&[("blog", 2)], 3), (of(&[("", 1), ("blog", 2)]), true));
}

/// Valkey numbers what it logs, and drops the oldest when its log is full.
#[test]
fn valkey_counts_the_entries_since_the_last_look_and_knows_when_some_are_gone() {
    let seen = |last| Seen::Redis {
        run: "a".into(),
        last,
    };
    let (slow, quick) = (1_500_000, 20_000);
    for (name, entries, run, before, count, lost, last) in [
        ("first look", vec![(3, slow)], "a", None, 0, false, 3),
        ("nothing new", vec![(3, slow)], "a", Some(3), 0, false, 3),
        (
            "one slow",
            vec![(5, slow), (4, quick), (3, slow)],
            "a",
            Some(3),
            1,
            false,
            5,
        ),
        ("exactly", vec![(4, 1_000_000)], "a", Some(3), 1, false, 4),
        (
            "some are gone",
            vec![(9, slow), (8, quick)],
            "a",
            Some(3),
            1,
            true,
            9,
        ),
        ("the log was emptied", vec![], "a", Some(3), 0, false, 3),
        ("another run", vec![(0, slow)], "b", Some(3), 1, false, 0),
    ] {
        let found = redis_new(&entries, run.into(), before.map(seen).as_ref());
        let sum: u64 = found.new.values().sum();
        assert_eq!((sum, found.lost), (count, lost), "{name}");
        let Seen::Redis { last: newest, .. } = found.seen else {
            panic!("{found:?}")
        };
        assert_eq!(newest, last, "{name}");
    }
}

fn target(driver: Driver, address: Ipv4Addr, port: u16, password: &str) -> Target {
    Target {
        driver,
        address,
        port,
        password: Zeroizing::new(password.to_owned()),
    }
}

/// A server that takes the connection and says nothing ends the look in a few seconds, with one connection and no second try.
#[tokio::test]
async fn a_server_that_says_nothing_is_asked_once() {
    for driver in [Driver::Pgsql, Driver::Mysql, Driver::Redis] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let taken = std::thread::spawn(move || {
            let held = listener.accept().unwrap();
            std::thread::sleep(Duration::from_secs(5));
            listener.set_nonblocking(true).unwrap();
            drop(held);
            listener.accept().is_ok()
        });
        let (began, silent) = (
            Instant::now(),
            target(driver, Ipv4Addr::LOCALHOST, port, "synthetic"),
        );
        assert_eq!(
            look(&silent, None, Vec::new()).await,
            Err(Fault::TimedOut),
            "{driver:?}"
        );
        assert!(began.elapsed() < Duration::from_secs(5), "{driver:?}");
        assert!(!taken.join().unwrap(), "{driver:?} was asked again");
    }
}

// ---- real servers ----

/// Words that no measurement may have.
const SECRETS: [&str; 3] = ["hunter2", "syntheticowner", "synthetic-owner-password"];

fn keeps_secrets(look: &Look) {
    let seen = look.slow.as_ref().map(|slow| json!(slow.seen).to_string());
    let all = format!("{look:?} {}", seen.unwrap_or_default());
    for secret in SECRETS {
        assert!(!all.contains(secret), "{secret}: {all}");
    }
}

/// A server of `driver` on its own, with the database `shop` of `syntheticowner`, and what Orbit logs in with.
struct Real {
    server: Throwaway,
    target: Target,
    state: tempfile::TempDir,
}

impl Real {
    fn start(driver: Driver) -> Self {
        let address = std::env::var("ORBIT_PROOF_ADDRESS").expect("the address of a Docker host");
        let address: Ipv4Addr = address.parse().unwrap();
        let prefix = format!("orbit-look-{}", uuid::Uuid::new_v4().simple());
        let state = tempfile::tempdir().unwrap();
        let settings = Settings {
            prefix: &prefix,
            state: state.path().to_str().unwrap(),
            ..crate::test_settings()
        };
        let server = proof::server(&settings, driver, address);
        let password = uuid::Uuid::new_v4().simple().to_string();
        let port = server.0.port;
        if driver == Driver::Redis {
            crate::valkey::server_create(settings.state, &server.0, &[address], &password, &[])
                .unwrap();
        } else {
            init_server(&server.0, address, &password);
            let shop = json!({
                "driver": driver.as_str(), "address": address, "port": port, "root_password": password,
                "database": "shop", "username": SECRETS[1], "password": SECRETS[2],
            });
            create(&settings, &shop).unwrap();
        }
        Self {
            target: target(driver, address, port, &password),
            server,
            state,
        }
    }

    fn look(&self, seen: Option<&Seen>, sizes: &[&str]) -> Result<Look, Fault> {
        let sizes = sizes.iter().map(|name| (*name).to_owned()).collect();
        let look = session::block_on(look(&self.target, seen, sizes)).unwrap();
        look.iter().for_each(keeps_secrets);
        look
    }

    /// The slow queries since `seen`, by database, which is then the newest look.
    fn slow(&self, seen: &mut Seen) -> BTreeMap<String, u64> {
        let slow = self.look(Some(seen), &[]).unwrap().slow.unwrap();
        assert!(!slow.lost);
        *seen = slow.seen;
        slow.new
    }

    fn docker(&self, act: impl AsyncFnOnce(orbit_docker::Client, &str)) {
        let id = inspect(&self.server.0).id;
        docker::run(Duration::from_secs(60), async |client| {
            act(client, &id).await;
            Ok(())
        })
        .unwrap();
    }

    fn stopped(&self) {
        self.docker(async |client, id| {
            client.stop(id).await.unwrap();
        });
        let began = Instant::now();
        assert_eq!(self.look(None, &["shop"]), Err(Fault::Refused));
        assert!(began.elapsed() < Duration::from_secs(4));
        assert_ne!(
            inspect(&self.server.0).status,
            "running",
            "a look starts nothing"
        );
    }
}

fn shop(count: u64) -> BTreeMap<String, u64> {
    BTreeMap::from([("shop".to_owned(), count)])
}

fn unchanged(before: &ContainerMeta, after: &ContainerMeta) {
    assert_eq!((&before.id, &before.status), (&after.id, &after.status));
}

/// Needs Docker. `ORBIT_PROOF_ADDRESS` is a private address of this machine, such as the one of Docker's bridge.
#[test]
#[ignore = "runs a real PostgreSQL in Docker"]
fn a_real_postgresql_tells_its_connections_slow_queries_and_sizes() {
    let real = Real::start(Driver::Pgsql);
    let (address, port) = (real.target.address, real.target.port);
    let owner = session::pg_options(address, port, SECRETS[1], SECRETS[2], "shop", None);
    let container = inspect(&real.server.0);
    let before = real.look(None, &["shop", "gone"]).unwrap();
    assert_eq!((before.connections, before.limit), (0, 100));
    let first = before.slow.unwrap();
    assert!(first.new.is_empty() && first.by_database, "{first:?}");
    let mut seen = first.seen;

    session::block_on(async {
        let mut held = Vec::new();
        for _ in 0..3 {
            held.push(session::pg_connect(&owner).await.unwrap());
        }
        let now = look(&real.target, Some(&seen), Vec::new()).await.unwrap();
        assert_eq!(now.connections, 3);
        let size: i64 = sqlx::query_scalar("SELECT pg_database_size('shop')")
            .fetch_one(&mut held[0])
            .await
            .unwrap();
        assert_eq!(before.sizes["shop"], u64::try_from(size).ok());
        assert_eq!(before.sizes["gone"], None);
    })
    .unwrap();

    let run = |sql: &str, times: &[f64]| {
        session::block_on(async {
            let mut connection = session::pg_connect(&owner).await.unwrap();
            for seconds in times {
                let query = sqlx::query(AssertSqlSafe(sql.to_owned())).bind(seconds);
                query.execute(&mut connection).await.unwrap();
            }
            connection.close().await.unwrap();
        })
        .unwrap();
    };
    run("SELECT pg_sleep($1) /* hunter2 */", &[1.5]);
    assert_eq!(real.slow(&mut seen), shop(1));
    assert_eq!(real.slow(&mut seen), BTreeMap::new());
    // The same statement, now mostly quick.
    let mixed = [vec![0.001; 40], vec![1.4; 2]].concat();
    run("SELECT pg_sleep($1) /* hunter2 */", &mixed);
    assert_eq!(real.slow(&mut seen), shop(2));
    run("SELECT pg_sleep($1), 'hunter2'", &[0.9]);
    assert_eq!(real.slow(&mut seen), BTreeMap::new());
    // The same statement slows down for the first time. What it took before is no part of that.
    run("SELECT pg_sleep($1), 'hunter2'", &[1.5]);
    assert_eq!(real.slow(&mut seen), shop(1));
    assert_eq!(real.slow(&mut seen), BTreeMap::new());
    // One of two in the same minute.
    run("SELECT pg_sleep($1), 'hunter2'", &[0.9, 1.4]);
    assert_eq!(real.slow(&mut seen), shop(1));
    // An agent that starts again knows only the slow ones from before.
    let kept = json!(seen).to_string();
    run("SELECT pg_sleep($1), 2", &[0.9]);
    assert_eq!(real.slow(&mut seen), BTreeMap::new());
    run("SELECT pg_sleep($1), 2", &[1.5]);
    seen = serde_json::from_str(&kept).unwrap();
    assert_eq!(real.slow(&mut seen), shop(1));
    assert_eq!(real.slow(&mut seen), BTreeMap::new());
    unchanged(&container, &inspect(&real.server.0));

    // What a server was asked about by Orbit is no query of anybody: even a slow look would not count.
    let kept = restart_keeps(&real, &mut seen);
    assert_eq!(kept, BTreeMap::new());

    // No client gets in any more but an administrator. That one asks nothing else then.
    session::block_on(async {
        let mut held = Vec::new();
        while let Ok(one) = session::pg_connect(&owner).await {
            held.push(one);
        }
        assert_eq!(held.len(), 97);
        let full = look(&real.target, Some(&seen), vec!["shop".into()]).await;
        assert!(full.is_err(), "{full:?}");
    })
    .unwrap();

    // As many connections as it takes, those for administrators included.
    session::block_on(async {
        let admin = session::Admin::new(address, port, &real.target.password);
        let options = admin.pg_options("postgres", None);
        let mut held = Vec::new();
        while let Ok(one) = session::pg_connect(&options).await {
            held.push(one);
        }
        assert_eq!(held.len(), 100);
        let full = look(&real.target, Some(&seen), vec!["shop".into()]).await;
        assert_eq!(full, Err(Fault::Refused));
    })
    .unwrap();
    real.stopped();
}

/// A restart by a person loses no count, and counts nothing again.
fn restart_keeps(real: &Real, seen: &mut Seen) -> BTreeMap<String, u64> {
    restart(&real.server.0, real.target.address);
    real.slow(seen)
}

/// A server from before this release has no `pg_stat_statements`. It tells the rest, Orbit's next converge leaves it running as it is,
/// and it counts once a person restarted it, without anything else done by hand.
#[test]
#[ignore = "runs a real PostgreSQL in Docker"]
fn a_real_postgresql_from_before_is_left_as_it_is_until_a_person_restarts_it() {
    let real = Real::start(Driver::Pgsql);
    let (server, address) = (&real.server.0, real.target.address);
    let former = ["postgres", "-c", "wal_level=logical"].map(str::to_owned);
    docker::run(Duration::from_secs(60), async |client| {
        let new = client.inspect(&server.container).await?.unwrap();
        client.stop(&new.id).await?;
        client.remove(&new).await?;
        let spec = Spec {
            command: Some(former.to_vec()),
            ..database::spec(server, &[address])
        };
        let id = client.create(&server.container, spec).await?;
        client.start(&id).await.map(drop)
    })
    .unwrap();
    let at = SocketAddr::from((address, server.port));
    database::ready(Driver::Pgsql, at).unwrap();
    let admin = session::Admin::new(address, server.port, &real.target.password);
    let run = |sql: &'static str| {
        session::block_on(async {
            let mut connection = admin.pg_connect("postgres", None).await.unwrap();
            sqlx::raw_sql(sql).execute(&mut connection).await.unwrap();
        })
        .unwrap();
    };
    run("DROP EXTENSION pg_stat_statements");

    let container = inspect(server);
    let (changed, _) = init_server(server, address, &real.target.password);
    assert!(!changed);
    unchanged(&container, &inspect(server));
    let untold = real.look(None, &["shop"]).unwrap();
    assert_eq!((untold.limit, untold.slow), (100, None));
    assert!(untold.sizes["shop"] > Some(1_000_000));

    // A person restarts it with `database:server:restart`.
    let settings = Settings {
        prefix: &server.prefix,
        state: real.state.path().to_str().unwrap(),
        ..crate::test_settings()
    };
    let mut params = json!({
        "driver": "pgsql", "slug": server.slug, "tag": "18", "port": server.port, "address": address,
        "password": *real.target.password,
    });
    let restart = params.clone();
    // A create restarts no server, whatever else it says.
    params["restart"] = json!(true);
    params["rebind"] = json!(true);
    let order = || crate::server_create(&settings, &params, || Ok(None), |_, _| Ok(None));
    assert_eq!(order().unwrap()["restarted"], serde_json::Value::Null);
    unchanged(&container, &inspect(server));
    run("CREATE TABLE kept (id int); INSERT INTO kept VALUES (7)");
    let done = crate::server_restart(&settings, &restart, || Ok(None), |_, _| Ok(None)).unwrap();
    assert_eq!(
        (&done["changed"], &done["restarted"]),
        (&json!(true), &json!(true))
    );
    assert_ne!(inspect(server).id, container.id);
    assert_eq!(inspect(server).status, "running");
    // What Orbit does by itself afterwards leaves it as it is again.
    let restarted = inspect(server);
    order().unwrap();
    unchanged(&restarted, &inspect(server));
    run("INSERT INTO kept SELECT 1 / (count(*) = 1)::int FROM kept WHERE id = 7");
    let mut seen = real.look(None, &[]).unwrap().slow.unwrap().seen;
    run("SELECT pg_sleep(1.2)");
    assert_eq!(
        real.slow(&mut seen),
        BTreeMap::from([("postgres".to_owned(), 1)])
    );
    assert_eq!(real.slow(&mut seen), BTreeMap::new());
}

#[test]
#[ignore = "runs a real MySQL in Docker"]
fn a_real_mysql_tells_its_connections_slow_queries_and_sizes() {
    let real = Real::start(Driver::Mysql);
    let (address, port) = (real.target.address, real.target.port);
    let owner = session::my_options(address, port, SECRETS[1], SECRETS[2], "shop");
    let container = inspect(&real.server.0);
    let run = |sql: &[&str]| {
        session::block_on(async {
            let mut connection = session::my_connect(&owner).await.unwrap();
            for sql in sql {
                let query = sqlx::raw_sql(AssertSqlSafe((*sql).to_owned()));
                query.execute(&mut connection).await.unwrap();
            }
            connection.close().await.unwrap();
        })
        .unwrap();
    };
    run(&[
        "CREATE TABLE items (id INT PRIMARY KEY)",
        "INSERT INTO items VALUES (1)",
    ]);
    let before = real.look(None, &["shop", "gone"]).unwrap();
    assert_eq!((before.connections, before.limit), (0, 151));
    // The one table has a file of seven pages of 16 KiB, as the server makes it.
    assert_eq!(before.sizes["shop"], Some(114_688));
    assert_eq!(before.sizes["gone"], None);
    let first = before.slow.unwrap();
    assert!(first.new.is_empty() && first.by_database, "{first:?}");
    let mut seen = first.seen;

    session::block_on(async {
        let mut held = Vec::new();
        for _ in 0..3 {
            held.push(session::my_connect(&owner).await.unwrap());
        }
        let now = look(&real.target, Some(&seen), Vec::new()).await.unwrap();
        assert_eq!(now.connections, 3);
    })
    .unwrap();

    run(&["SELECT SLEEP(1.5) /* hunter2 */"]);
    assert_eq!(real.slow(&mut seen), shop(1));
    assert_eq!(real.slow(&mut seen), BTreeMap::new());
    run(&[
        "SELECT SLEEP(0.01)",
        "SELECT SLEEP(1.1)",
        "SELECT SLEEP(0.9), 'hunter2'",
        "SELECT SLEEP(1.01)",
    ]);
    assert_eq!(real.slow(&mut seen), shop(2));
    unchanged(&container, &inspect(&real.server.0));
    assert_eq!(restart_keeps(&real, &mut seen), BTreeMap::new());
    run(&["SELECT SLEEP(1.2)"]);
    assert_eq!(real.slow(&mut seen), shop(1));
    // MySQL does not say in which database a client executed a prepared statement, as many frameworks do.
    session::block_on(async {
        let mut connection = session::my_connect(&owner).await.unwrap();
        for seconds in [0.1, 1.2] {
            let query = sqlx::query("SELECT SLEEP(?), 'hunter2'").bind(seconds);
            query.execute(&mut connection).await.unwrap();
        }
        connection.close().await.unwrap();
    })
    .unwrap();
    let prepared = real.look(Some(&seen), &[]).unwrap().slow.unwrap();
    assert_eq!(prepared.new, BTreeMap::from([(String::new(), 1)]));
    assert!(prepared.unplaced);
    seen = prepared.seen;
    assert_eq!(real.slow(&mut seen), BTreeMap::new());

    // Every client slot is taken. MySQL keeps one more for an administrator, who learns that it is full and asks nothing else.
    session::block_on(async {
        let mut held = Vec::new();
        while let Ok(one) = session::my_connect(&owner).await {
            held.push(one);
        }
        assert_eq!(held.len(), 151);
        let admin = session::Admin::new(address, port, &real.target.password);
        let asked = async || -> (i64, i64) {
            let mut connection = session::my_connect(&admin.my_options("mysql")).await.unwrap();
            let asked = sqlx::query_as(
                "SELECT (SELECT CAST(VARIABLE_VALUE AS SIGNED) FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Connections'), \
                 (SELECT CAST(COALESCE(SUM(COUNT_STAR), 0) AS SIGNED) FROM performance_schema.events_statements_summary_by_digest \
                  WHERE SCHEMA_NAME = 'performance_schema' AND (DIGEST_TEXT LIKE '%INNODB_TABLESPACES%' OR DIGEST_TEXT LIKE '%histogram_by_digest%'))",
            );
            let asked = asked.fetch_one(&mut connection).await.unwrap();
            connection.close().await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            asked
        };
        let before = asked().await;
        assert!(before.1 > 0, "the looks before asked for both");
        let full = look(&real.target, Some(&seen), vec!["shop".into()]).await;
        assert!(full.is_err(), "{full:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = asked().await;
        // The look came once, and so did this question.
        assert_eq!((after.0 - before.0, after.1), (2, before.1));
    })
    .unwrap();

    // Named and prepared ones together: the database keeps its own, and the other is told apart.
    let mut seen = real.look(None, &[]).unwrap().slow.unwrap().seen;
    session::block_on(async {
        let mut connection = session::my_connect(&owner).await.unwrap();
        let prepared = sqlx::query("SELECT SLEEP(?)").bind(1.2);
        prepared.execute(&mut connection).await.unwrap();
        connection.close().await.unwrap();
    })
    .unwrap();
    run(&["SELECT SLEEP(1.5)"]);
    let both = real.look(Some(&seen), &[]).unwrap().slow.unwrap();
    let one = |name: &str| (name.to_owned(), 1);
    assert_eq!(both.new, BTreeMap::from([one(""), one("shop")]));
    assert!(both.unplaced);
    seen = both.seen;
    run(&["SELECT SLEEP(1.5)"]);
    let later = real.look(Some(&seen), &[]).unwrap().slow.unwrap();
    assert_eq!((later.new, later.unplaced), (shop(1), false));
    seen = later.seen;
    // MySQL has room for so many statements. What comes after these is in no schema.
    let many: String = (0..11_000)
        .map(|at| format!("SELECT 1 AS a{at};"))
        .collect();
    run(&[&many, "SELECT SLEEP(1.1) AS unheard"]);
    let full = real.look(Some(&seen), &[]).unwrap().slow.unwrap();
    assert_eq!((full.new, full.unplaced), (BTreeMap::from([one("")]), true));
    real.stopped();
}

#[test]
#[ignore = "runs a real Valkey in Docker"]
fn a_real_valkey_tells_its_connections_and_slow_commands() {
    let real = Real::start(Driver::Redis);
    let at = SocketAddr::from((real.target.address, real.target.port));
    let login = || Client::authenticate(at, "default", &real.target.password).unwrap();
    let container = inspect(&real.server.0);
    let mut seen = {
        let before = real.look(None, &["0"]).unwrap();
        assert_eq!((before.connections, before.limit), (0, 10_000));
        assert!(before.sizes.is_empty());
        let first = before.slow.unwrap();
        assert!(first.new.is_empty() && !first.by_database, "{first:?}");
        first.seen
    };
    let mut held = [login(), login(), login()];
    assert_eq!(real.look(None, &[]).unwrap().connections, 3);
    let mut busy = |milliseconds: u32| {
        // The server's own time stands still within a script.
        let wait = format!(
            "local till = os.clock() + {milliseconds} / 1000 repeat until os.clock() > till return 'hunter2'"
        );
        let done = held[0].command(&["EVAL", &wait, "0"]).unwrap();
        assert_eq!(done.as_str(), Some("hunter2"));
    };
    let one = BTreeMap::from([(String::new(), 1)]);
    busy(1500);
    assert_eq!(real.slow(&mut seen), one);
    assert_eq!(real.slow(&mut seen), BTreeMap::new());
    busy(200);
    busy(1100);
    assert_eq!(real.slow(&mut seen), one);
    unchanged(&container, &inspect(&real.server.0));

    // A log that is full drops what was there first, and one that is off has nothing.
    let mut admin = login();
    let mut set = |name: &str, value: &str| {
        let done = admin.command(&["CONFIG", "SET", name, value]).unwrap();
        assert_eq!(done, Resp::Ok);
    };
    set("slowlog-max-len", "1");
    busy(50);
    busy(50);
    assert!(real.look(Some(&seen), &[]).unwrap().slow.unwrap().lost);
    for off in ["-1", "1000001"] {
        set("slowlog-log-slower-than", off);
        assert_eq!(real.look(Some(&seen), &[]).unwrap().slow, None, "{off}");
    }
    set("slowlog-log-slower-than", "10000");
    // It takes no client beyond its limit, also none from Orbit.
    set("maxclients", "4");
    assert_eq!(real.look(Some(&seen), &[]), Err(Fault::Refused));
    drop((held, admin));
    restart(&real.server.0, real.target.address);
    assert_eq!(real.slow(&mut seen), BTreeMap::new());
    real.stopped();
}
