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
            lost: false,
            seen: Seen::Mysql {
                databases: BTreeMap::new(),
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

/// A new counter shows zero until Prometheus saw it. What the Hub does not have counts for the server alone, and no name is shown.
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
        ledger.render(&measured, at(seconds).timestamp())
    };
    let first = round(
        0,
        look(7, &[("shop", 1)], &[("shop", Some(4096)), ("blog", None)]),
    );
    let expected = [
        "orbit_database_connections{server=\"3\"} 7",
        "orbit_database_connections_max{server=\"3\"} 100",
        "orbit_database_slow_queries_total{server=\"3\"} 0",
        "orbit_database_slow_queries_total{server=\"3\",database=\"12\"} 0",
        "orbit_database_slow_queries_total{server=\"3\",database=\"15\"} 0",
        "orbit_database_size_bytes{server=\"3\",database=\"12\"} 4096",
    ];
    assert_eq!(lines(&first), expected);
    for (family, kind) in [
        ("connections", "gauge"),
        ("connections_max", "gauge"),
        ("slow_queries_total", "counter"),
        ("size_bytes", "gauge"),
    ] {
        let family = format!("# TYPE orbit_database_{family} {kind}\n");
        assert_eq!(first.matches(&family).count(), 1, "{family}");
    }
    let later = round(120, look(9, &[("shop", 2), ("shop_test", 4)], &[]));
    let slow: Vec<_> = lines(&later)
        .into_iter()
        .filter(|line| line.contains("slow"))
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
    // What was still in the log counts.
    let text = round(240, look(5, &[], &[]));
    assert!(
        text.contains("slow_queries_total{server=\"3\",database=\"12\"} 4"),
        "{text}"
    );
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
    assert_eq!(lines(&text), first);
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

    // Nobody reads the numbers without the host exporter.
    std::fs::remove_dir_all(&exported).unwrap();
    rounds.round(&uplink, &key).await.unwrap();
    assert!(!exported.exists());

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
