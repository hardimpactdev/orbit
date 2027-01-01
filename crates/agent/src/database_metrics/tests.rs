use std::io::{BufRead as _, BufReader, Write as _};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use orbit_agent_database::measure::Slow;
use orbit_bus_proto::Refusal;

use super::*;
use crate::test_bus::{Line, logs};

const PASSWORD: &str = "synthetic-hunter2";

fn known(id: i64, driver: Driver, databases: &[(i64, &str)]) -> Known {
    Known {
        id,
        slug: format!("server-{id}"),
        databases: databases
            .iter()
            .map(|(id, name)| Database {
                id: *id,
                name: (*name).into(),
            })
            .collect(),
        target: Arc::new(Target {
            driver,
            address: Ipv4Addr::LOCALHOST,
            port: 1,
            password: Zeroizing::new(PASSWORD.into()),
        }),
    }
}

/// A look at a server with so many connections and new slow queries.
fn look(connections: u64, new: &[(&str, u64)], sizes: &[(&str, Option<u64>)]) -> Look {
    let named = |(name, n): &(&str, _)| ((*name).to_owned(), *n);
    Look {
        connections,
        limit: 100,
        slow: Some(Slow {
            new: new.iter().map(named).collect(),
            by_database: true,
            unplaced: false,
            lost: false,
            seen: Seen::Mysql {
                databases: BTreeMap::new(),
                all: 0,
                beside: 0,
            },
        }),
        sizes: sizes
            .iter()
            .map(|(name, bytes)| ((*name).to_owned(), *bytes))
            .collect(),
    }
}

fn at(seconds: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(1_798_600_000 + seconds, 0).unwrap()
}

/// The lines of `text` but for the types.
fn lines(text: &str) -> Vec<&str> {
    text.lines().filter(|line| !line.starts_with('#')).collect()
}

/// A counter says since when it counts, so that what it has when it is first scraped is known to be new. What the Hub does not have counts
/// for the server alone, and no name is shown.
#[test]
fn a_server_shows_what_was_measured_by_the_ids_of_the_hub() {
    let (mut ledger, server) = (
        Ledger::default(),
        known(3, Driver::Pgsql, &[(12, "shop"), (15, "blog")]),
    );
    let mut round = |seconds, look| {
        let measured = [Measured {
            server: &server,
            look,
        }];
        ledger.add(&measured[0], at(seconds));
        ledger.render(&measured)
    };
    let first = round(
        0,
        look(7, &[("shop", 1)], &[("shop", Some(4096)), ("blog", None)]),
    );
    let expected = [
        "orbit_database_connections{server=\"3\"} 7",
        "orbit_database_connections_max{server=\"3\"} 100",
        "orbit_database_slow_queries_total{server=\"3\"} 0",
        "orbit_database_slow_queries_total{server=\"3\",database=\"12\"} 1",
        "orbit_database_slow_queries_total{server=\"3\",database=\"15\"} 0",
        "orbit_database_slow_queries_start_timestamp_seconds{server=\"3\"} 1798600000",
        "orbit_database_slow_queries_start_timestamp_seconds{server=\"3\",database=\"12\"} 1798600000",
        "orbit_database_slow_queries_start_timestamp_seconds{server=\"3\",database=\"15\"} 1798600000",
        "orbit_database_size_bytes{server=\"3\",database=\"12\"} 4096",
    ];
    assert_eq!(lines(&first), expected);
    for (family, kind) in [
        ("connections", "gauge"),
        ("connections_max", "gauge"),
        ("slow_queries_total", "counter"),
        ("slow_queries_start_timestamp_seconds", "gauge"),
        ("size_bytes", "gauge"),
    ] {
        let family = format!("# TYPE orbit_database_{family} {kind}\n");
        assert_eq!(first.matches(&family).count(), 1, "{family}");
    }
    let later = round(120, look(9, &[("shop", 2), ("shop_test", 4)], &[]));
    let slow: Vec<_> = lines(&later)
        .into_iter()
        .filter(|line| line.contains("slow_queries_total"))
        .collect();
    assert_eq!(
        slow,
        [
            "orbit_database_slow_queries_total{server=\"3\"} 4",
            "orbit_database_slow_queries_total{server=\"3\",database=\"12\"} 3",
            "orbit_database_slow_queries_total{server=\"3\",database=\"15\"} 0",
        ]
    );
    assert!(later.contains("size_bytes{server=\"3\",database=\"12\"} 4096"));
    assert!(
        !later.contains("shop") && !later.contains("server-3"),
        "{later}"
    );

    // One that lost entries of its log, or does not tell them, has no number and no zero. Its connections stay.
    for slow in [None, Some(true)] {
        let mut silent = look(5, &[("shop", 1)], &[]);
        silent.slow = slow.and_then(|lost| {
            Some(Slow {
                lost,
                ..silent.slow?
            })
        });
        let text = round(180, silent);
        assert!(!text.contains("slow_queries"), "{text}");
        assert!(text.contains("connections{server=\"3\"} 5"), "{text}");
    }
}

/// MySQL does not say in which database a prepared statement was. Those that it does say count in theirs all the same, in the same round
/// and later that day. Each is once in the server's and once in its own, and the exporter says when the last unknown one came.
#[test]
fn a_query_without_a_database_leaves_the_others_theirs() {
    let (mut ledger, server) = (
        Ledger::default(),
        known(3, Driver::Mysql, &[(12, "shop"), (15, "blog")]),
    );
    let mut round = |seconds, new: &[(&str, u64)]| {
        let mut look = look(5, new, &[]);
        look.slow.as_mut().unwrap().unplaced = new.iter().any(|(name, _)| name.is_empty());
        let measured = [Measured {
            server: &server,
            look,
        }];
        ledger.add(&measured[0], at(seconds));
        // As after a restart of the agent.
        ledger = serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
        let text = ledger.render(&measured);
        let value = |labels: &str| {
            let mut all = text.lines();
            all.find_map(|line| {
                let value =
                    line.strip_prefix(&format!("orbit_database_slow_queries_{labels}}} "))?;
                Some(value.parse::<i64>().unwrap())
            })
        };
        [
            value("total{server=\"3\""),
            value("total{server=\"3\",database=\"12\""),
            value("total{server=\"3\",database=\"15\""),
            value("unplaced_timestamp_seconds{server=\"3\"").map(|at| at - 1_798_600_000),
        ]
    };
    for (seconds, new, shown) in [
        (0, &[][..], [Some(0), Some(0), Some(0), None]),
        (60, &[("shop", 1)], [Some(0), Some(1), Some(0), None]),
        // One that was prepared, alone and beside one of the shop.
        (120, &[("", 1)], [Some(1), Some(1), Some(0), Some(120)]),
        (3600, &[("shop", 1)], [Some(1), Some(2), Some(0), Some(120)]),
        (
            7200,
            &[("", 2), ("shop", 1), ("blog", 1)],
            [Some(3), Some(3), Some(1), Some(7200)],
        ),
        (90_000, &[], [Some(3), Some(3), Some(1), Some(7200)]),
    ] {
        assert_eq!(round(seconds, new), shown, "{seconds}");
    }
}

/// A size is read at once for a new database and then every hour, the one that waited longest first. What a server said before stays
/// when it has no answer, with the time at which it said so.
#[test]
fn sizes_are_read_once_an_hour() {
    let (mut ledger, server) = (
        Ledger::default(),
        known(3, Driver::Mysql, &[(12, "shop"), (15, "blog"), (16, "new")]),
    );
    let due = |ledger: &Ledger, seconds| ledger.due(&server, at(seconds).timestamp());
    let add = |ledger: &mut Ledger, seconds, sizes: &[(&str, Option<u64>)]| {
        let look = look(1, &[], sizes);
        ledger.add(
            &Measured {
                server: &server,
                look,
            },
            at(seconds),
        );
    };
    assert_eq!(due(&ledger, 0), ["shop", "blog", "new"]);
    // The server came no further in the first round.
    add(&mut ledger, 0, &[("shop", Some(10)), ("blog", None)]);
    assert_eq!(due(&ledger, 60), ["new"]);
    add(&mut ledger, 60, &[("new", Some(30))]);
    assert!(due(&ledger, 3500).is_empty());
    assert_eq!(due(&ledger, 3600), ["shop", "blog"]);
    add(&mut ledger, 3600, &[("shop", None), ("blog", Some(20))]);
    assert_eq!(due(&ledger, 3660), ["new"]);
    let size = |id| ledger.sizes[&id].size.unwrap();
    assert_eq!((size(12).bytes, size(12).observed_at), (10, at(0)));
    assert_eq!((size(15).bytes, size(15).observed_at), (20, at(3600)));
    assert!(
        ledger
            .due(&known(4, Driver::Redis, &[(13, "0")]), 0)
            .is_empty()
    );

    // What the Hub no longer has is forgotten.
    ledger.retain(&[known(3, Driver::Mysql, &[(15, "blog")])]);
    assert_eq!(ledger.sizes.keys().collect::<Vec<_>>(), [&15]);
    let counted = &ledger.servers[&3].databases;
    assert_eq!(counted.keys().collect::<Vec<_>>(), [&NONE, &15]);
    ledger.retain(&[]);
    assert_eq!(ledger, Ledger::default());
}

/// A Valkey server with the slow commands that `slow` says, which takes [`PASSWORD`] and counts who comes.
struct Valkey {
    port: u16,
    slow: Arc<AtomicU64>,
    came: Arc<AtomicUsize>,
}

impl Valkey {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let valkey = Self {
            port: listener.local_addr().unwrap().port(),
            slow: Arc::default(),
            came: Arc::default(),
        };
        let (slow, came) = (Arc::clone(&valkey.slow), Arc::clone(&valkey.came));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                came.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(stream.unwrap());
                while let Some(command) = command(&mut reader) {
                    let bulk = |text: &str| format!("${}\r\n{text}\r\n", text.len());
                    let answer = match &*command[0] {
                        "AUTH" if command[2] == PASSWORD => "+OK\r\n".into(),
                        "INFO" => {
                            bulk("# Server\r\nrun_id:a1\r\n# Clients\r\nconnected_clients:5\r\n")
                        }
                        "CONFIG" => {
                            let all = [
                                "maxclients",
                                "10000",
                                "slowlog-log-slower-than",
                                "10000",
                                "slowlog-max-len",
                                "128",
                            ];
                            format!("*6\r\n{}", all.map(bulk).concat())
                        }
                        "EVAL_RO" => {
                            let count = slow.load(Ordering::SeqCst);
                            let entries = (0..count)
                                .rev()
                                .map(|id| format!("*2\r\n:{id}\r\n:1500000\r\n"));
                            format!("*{count}\r\n{}", entries.collect::<String>())
                        }
                        _ => "-ERR synthetic-hunter2\r\n".into(),
                    };
                    if reader.get_mut().write_all(answer.as_bytes()).is_err() {
                        break;
                    }
                }
            }
        });
        valkey
    }
}

fn command(reader: &mut BufReader<std::net::TcpStream>) -> Option<Vec<String>> {
    let mut line = || {
        let mut line = String::new();
        let read = reader.read_line(&mut line).ok()?;
        (read > 0).then(|| line.trim_end().to_owned())
    };
    let count = line()?.strip_prefix('*')?.parse().ok()?;
    (0..count)
        .map(|_| {
            line()?;
            line()
        })
        .collect()
}

/// A node on which the Hub records two active servers: one that answers and one that is down.
#[tokio::test(flavor = "multi_thread")]
async fn each_round_shows_the_servers_that_answer_and_an_agent_that_starts_again_goes_on() {
    let (log, _logging) = logs();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().to_str().unwrap();
    let exported = dir.path().join("exported");
    std::fs::create_dir(&exported).unwrap();
    let shown = exported.join("orbit-databases.prom");
    let valkey = Valkey::start();
    let key = Arc::new(SealKey::generate());
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let down = free.local_addr().unwrap().port();
    drop(free);
    let server = |id: i64, slug: &str, port| Server {
        id,
        slug: slug.into(),
        driver: "redis".into(),
        address: Ipv4Addr::LOCALHOST,
        port,
        sealed_password: orbit_proto::seal::seal(&key.public(), PASSWORD.as_bytes()).unwrap(),
        databases: Vec::new(),
    };
    let servers = Servers {
        servers: vec![server(4, "cache", valkey.port), server(5, "down", down)],
    };
    let answer = serde_json::to_vec(&servers).unwrap();
    assert!(!String::from_utf8_lossy(&answer).contains(PASSWORD));
    let mut line = Line::start().await;
    line.answer(ask::DATABASE_SERVERS, move |_| Ok(answer.clone()))
        .await;
    let uplink = line.uplink();

    let mut rounds = Rounds::new("orbit-look-test", state, shown.clone());
    // No server is active here, so none is asked about.
    rounds.round(&uplink, &key).await.unwrap();
    assert!(!shown.exists() && sizes(state).is_none());
    assert_eq!(valkey.came.load(Ordering::SeqCst), 0);
    let active = ["cache", "down"].map(str::to_owned);
    server::update_active(&rounds.active, |all| all.extend(active)).unwrap();

    rounds.round(&uplink, &key).await.unwrap();
    let text = std::fs::read_to_string(&shown).unwrap();
    let first = [
        "orbit_database_connections{server=\"4\"} 4",
        "orbit_database_connections_max{server=\"4\"} 10000",
        "orbit_database_slow_queries_total{server=\"4\"} 0",
    ];
    assert_eq!(lines(&text)[..3], first);
    // Each was asked once in that round.
    assert_eq!(valkey.came.load(Ordering::SeqCst), 1);
    assert_eq!(rounds.faults.keys().collect::<Vec<_>>(), [&5]);
    assert_eq!(sizes(state), Some(BTreeMap::new()));

    // Two slow commands, and a Hub that says nothing any more.
    line.silence();
    line.answer(ask::DATABASE_SERVERS, |_| {
        Err(Refusal::new("hub.not_ready", "synthetic"))
    })
    .await;
    valkey.slow.store(2, Ordering::SeqCst);
    rounds.round(&uplink, &key).await.unwrap();
    let counted = |rounds: &Rounds| rounds.ledger.servers[&4].databases[&NONE].total;
    assert_eq!(counted(&rounds), 2);

    // The agent starts again, and the Hub is still away: there is no login, and so no number.
    let mut rounds = Rounds::new("orbit-look-test", state, shown.clone());
    rounds.round(&uplink, &key).await.unwrap();
    assert!(!shown.exists());
    line.silence();
    let back = serde_json::to_vec(&servers).unwrap();
    line.answer(ask::DATABASE_SERVERS, move |_| Ok(back.clone()))
        .await;
    valkey.slow.store(3, Ordering::SeqCst);
    for _ in 0..2 {
        rounds.round(&uplink, &key).await.unwrap();
        assert_eq!(counted(&rounds), 3, "nothing counts twice");
    }
    assert!(shown.exists());

    // No package made the folder, as where the exporter runs in Docker.
    std::fs::remove_dir_all(&exported).unwrap();
    rounds.round(&uplink, &key).await.unwrap();
    assert!(shown.exists());

    // The login is in no file and in no log, and neither is what a server said.
    let ledger = std::fs::read_to_string(&rounds.ledger_file).unwrap();
    let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(
        logged.contains("a database server was not measured"),
        "{logged}"
    );
    for text in [&ledger, &logged, &text] {
        assert!(!text.contains("hunter2"), "{text}");
    }
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(&rounds.ledger_file)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// Every moment after the first look at which a slow query ends, how long after a round Prometheus comes, and whether the database is new in
/// the second round.
fn moments() -> impl Iterator<Item = (i64, i64, bool)> {
    let ends = [0, 1, 10, 30, 59, 60, 61, 119].into_iter();
    ends.flat_map(|after| {
        let offsets = [0, 1, 10, 29, 50, 59].into_iter();
        offsets.flat_map(move |offset| [false, true].map(|came| (after, offset, came)))
    })
}

/// What the exporter shows of server `id` and its one database, which has the same ID, in rounds at every full minute from `start`. A slow
/// query ends `after` seconds after the first. With `came` the database is new in the round after the first.
fn shows(id: i64, start: i64, after: i64, came: bool) -> Vec<String> {
    let server = known(id, Driver::Pgsql, &[(id, "shop")]);
    let before = known(id, Driver::Pgsql, &[]);
    let mut ledger = Ledger::default();
    let rounds = (0..6).map(|round| {
        let seconds = round * 60;
        let ended = (seconds - 60..seconds).contains(&after) && round > 0;
        let server = if came && round == 0 { &before } else { &server };
        let measured = [Measured {
            server,
            look: look(1, if ended { &[("shop", 1)] } else { &[] }, &[]),
        }];
        let now = at(start + seconds);
        ledger.add(&measured[0], now);
        ledger.render(&measured)
    });
    rounds.collect()
}

/// The values of the counter of the database at each scrape, `offset` seconds after each round.
fn scraped(after: i64, offset: i64, came: bool) -> Vec<(i64, Option<u64>)> {
    let name = "orbit_database_slow_queries_total{server=\"3\",database=\"3\"} ";
    let texts = shows(3, 0, after, came).into_iter();
    let scrapes = texts.enumerate().map(|(round, text)| {
        let mut all = lines(&text).into_iter();
        let value = all.find_map(|line| line.strip_prefix(name));
        (
            round as i64 * 60 + offset,
            value.map(|value| value.parse().unwrap()),
        )
    });
    scrapes.collect()
}

/// Whenever a slow query ends and whenever Prometheus comes, it has the query within two minutes, and once.
#[test]
fn a_slow_query_is_scraped_within_two_minutes() {
    for (after, offset, came) in moments() {
        let scrapes = scraped(after, offset, came);
        let first = scrapes.iter().find(|(_, value)| *value == Some(1)).unwrap();
        assert!(
            first.0 - after <= 120,
            "after {after}, offset {offset}: {scrapes:?}"
        );
        assert_eq!(scrapes.last().unwrap().1, Some(1));
    }
}

/// The same of the read: two minutes after the query ended it has one for the server, the database and all together, and so it has hours
/// later. Also where an hour ends between two rounds.
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn a_slow_query_is_read_once_within_two_minutes() {
    use orbit_proto::dashboard::{Period, databases as read};

    // The first round is at 400 seconds into an hour. The others are 90 and 150 seconds before the end of it.
    let starts = [0, 3110, 3050];
    let cases: Vec<_> = starts
        .into_iter()
        .flat_map(|start| moments().map(move |(after, offset, came)| (start, after, offset, came)))
        .zip(1..)
        .collect();
    // Two of three machines got another exporter, before the third round or the fourth. It reads the same file.
    let port = |id: i64, round: usize| match id % 3 {
        0 => 9100,
        later if round as i64 > later => 19100,
        _ => 9100,
    };
    let mut families: BTreeMap<String, String> = BTreeMap::new();
    for ((start, after, offset, came), id) in &cases {
        for (round, text) in shows(*id, *start, *after, *came).iter().enumerate() {
            let time = at(start + round as i64 * 60 + offset).timestamp();
            let exporter = format!("node_exporter_build_info{{server=\"{id}\"}} 1");
            for line in lines(text).into_iter().chain([exporter.as_str()]) {
                let (name, rest) = line.split_once('{').unwrap();
                let (labels, value) = rest.split_once("} ").unwrap();
                let samples = families.entry(name.to_owned()).or_default();
                writeln!(
                    samples,
                    "{name}{{job=\"node_exporter\",instance=\"database-{id}:{}\",node=\"database-{id}\",{labels}}} {value} {time}",
                    port(*id, round)
                )
                .unwrap();
            }
        }
    }
    let mut samples = String::new();
    for (name, lines) in families {
        writeln!(samples, "# TYPE {name} unknown\n{lines}").unwrap();
    }
    let samples = samples.replace("\n\n", "\n") + "# EOF\n";

    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).display().to_string();
    std::fs::write(path("samples"), samples).unwrap();
    std::fs::write(path("config"), "global: {}\n").unwrap();
    let bin = std::env::var("ORBIT_TEST_PROMETHEUS").expect("a Prometheus release folder");
    let made = std::process::Command::new(format!("{bin}/promtool"))
        .args(["tsdb", "create-blocks-from", "openmetrics", "--quiet"])
        .args([path("samples"), path("data")])
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    struct Stopped(std::process::Child);
    impl Drop for Stopped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let server = std::process::Command::new(format!("{bin}/prometheus"))
        .arg(format!("--config.file={}", path("config")))
        .arg(format!("--storage.tsdb.path={}", path("data")))
        .arg("--storage.tsdb.retention.time=3650d")
        .arg(format!("--web.listen-address={address}"))
        .stderr(std::process::Stdio::null())
        .spawn();
    let _server = Stopped(server.unwrap());
    for _ in 0..300 {
        if tokio::net::TcpStream::connect(address).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let url = format!("http://{address}");
    // Those with a query that ended at the same moment are asked about at once.
    for same in cases.chunk_by(|((a, b, ..), _), ((c, d, ..), _)| (a, b) == (c, d)) {
        let ((start, after, ..), _) = same[0];
        for later in [120, 1800, 2 * 3600] {
            let since = at(start);
            let servers = same.iter().map(|(_, id)| read::Server {
                id: *id,
                node: format!("database-{id}"),
                since,
            });
            let databases = same.iter().map(|(_, id)| read::Database {
                id: *id,
                server: *id,
                since,
            });
            let query = read::Query {
                servers: servers.collect(),
                databases: databases.collect(),
                end: at(start + after + later),
                period: Period::Day,
            };
            let found = orbit_agent::dashboard::databases::answer(&url, &query, ANSWER).await;
            assert_eq!(found.fault(&query), None);
            let total = found.series[0].current.value;
            assert_eq!(total, Some(same.len() as f64), "{start} {after} {later}");
            for (case, id) in same {
                let server = found.servers.found.iter().find(|one| one.id == *id);
                let database = found.databases.found.iter().find(|one| one.id == *id);
                let (server, database) = (server.unwrap(), database.unwrap());
                for one in [&server.slow_queries, &database.slow_queries] {
                    assert_eq!(one.current.value, Some(1.0), "{case:?} {later}: {one:?}");
                }
            }
        }
    }
}

/// What a node measures arrives in the read, through the exporter that Orbit runs in Docker where the node has no native one. Needs Docker,
/// root for the folder of the exporter and the file systems it sees, and the Prometheus in `ORBIT_TEST_PROMETHEUS`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs a real node_exporter in Docker and a real Prometheus"]
async fn the_docker_exporter_brings_what_was_measured_into_the_read() {
    use orbit_docker::{Client, Spec};
    use orbit_proto::{
        dashboard::{Period, databases as read},
        docker::HostInspection,
    };
    use std::net::SocketAddrV4;

    const IMAGE: &str = "prom/node-exporter@sha256:3ac34ce007accad95afed72149e0d2b927b7e42fd1c866149b945b84737c62c3";
    let port = || {
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        free.local_addr().unwrap().port()
    };
    let (exporter, prometheus) = (port(), port());
    let dir = tempfile::tempdir().unwrap();
    let prefix = format!("orbit-look-{exporter}");
    let (valkey, key) = (Valkey::start(), Arc::new(SealKey::generate()));
    let servers = Servers {
        servers: vec![Server {
            id: 4,
            slug: "cache".into(),
            driver: "redis".into(),
            address: Ipv4Addr::LOCALHOST,
            port: valkey.port,
            sealed_password: orbit_proto::seal::seal(&key.public(), PASSWORD.as_bytes()).unwrap(),
            databases: Vec::new(),
        }],
    };
    let answer = serde_json::to_vec(&servers).unwrap();
    let mut line = Line::start().await;
    line.answer(ask::DATABASE_SERVERS, move |_| Ok(answer.clone()))
        .await;
    let uplink = line.uplink();
    // The folder that the agent uses on every node. Its file goes with this test.
    struct Gone(PathBuf, String, Option<std::process::Child>);
    impl Drop for Gone {
        fn drop(&mut self) {
            let _ = remove(&self.0);
            let _ = std::process::Command::new("docker")
                .args(["rm", "-f", &self.1])
                .output();
            if let Some(server) = &mut self.2 {
                let _ = server.kill();
                let _ = server.wait();
            }
        }
    }
    let mut gone = Gone(shown(&prefix), prefix.clone(), None);
    let mut rounds = Rounds::new(&prefix, dir.path().to_str().unwrap(), shown(&prefix));
    server::update_active(&rounds.active, |all| {
        all.insert("cache".into());
    })
    .unwrap();
    rounds.round(&uplink, &key).await.unwrap();

    let docker = Client::new(orbit_docker::SOCKET, Duration::from_secs(60)).unwrap();
    docker.ensure_image(IMAGE).await.unwrap();
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, exporter);
    let spec = Spec {
        image: IMAGE.into(),
        command: Some(orbit_proto::metrics::node_exporter_arguments(address)),
        host_network: true,
        host_inspection: Some(HostInspection::Filesystem),
        ..Default::default()
    };
    let id = docker.create(&prefix, spec).await.unwrap();
    docker.start(&id).await.unwrap();

    let config = format!(
        "global:\n  scrape_interval: 1s\nscrape_configs:\n  - job_name: node_exporter\n    static_configs:\n      - targets: ['{address}']\n        labels: {{node: database-1}}\n"
    );
    std::fs::write(dir.path().join("prometheus.yml"), config).unwrap();
    let bin = std::env::var("ORBIT_TEST_PROMETHEUS").expect("a Prometheus release folder");
    let server = std::process::Command::new(format!("{bin}/prometheus"))
        .arg(format!(
            "--config.file={}",
            dir.path().join("prometheus.yml").display()
        ))
        .arg(format!(
            "--storage.tsdb.path={}",
            dir.path().join("data").display()
        ))
        .arg(format!("--web.listen-address=127.0.0.1:{prometheus}"))
        .stderr(std::process::Stdio::null())
        .spawn();
    gone.2 = Some(server.unwrap());
    let url = format!("http://127.0.0.1:{prometheus}");
    // What the read has, once `enough` of it is there.
    let asked = async |enough: &dyn Fn(&read::Reply) -> bool| {
        let mut reply = None;
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let query = read::Query {
                servers: vec![read::Server {
                    id: 4,
                    node: "database-1".into(),
                    since: chrono::Utc::now() - chrono::TimeDelta::minutes(3),
                }],
                databases: Vec::new(),
                end: chrono::Utc::now(),
                period: Period::Day,
            };
            let found = orbit_agent::dashboard::databases::answer(&url, &query, ANSWER).await;
            assert_eq!(found.fault(&query), None);
            if enough(&found) {
                return found;
            }
            reply = Some(found);
        }
        panic!("the read never had it: {reply:?}")
    };
    let slow = |reply: &read::Reply| reply.series[0].current.value;
    let first = asked(&|reply| slow(reply) == Some(0.0)).await;
    let own = &first.servers.found[0];
    assert_eq!(
        (own.connections.current.value, own.limit),
        (Some(0.0004), Some(10_000.0))
    );
    valkey.slow.store(2, Ordering::SeqCst);
    rounds.round(&uplink, &key).await.unwrap();
    asked(&|reply| slow(reply) == Some(2.0)).await;
}
