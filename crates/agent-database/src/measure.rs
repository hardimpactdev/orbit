//! What a managed server says about itself: how many connections it has and takes, how many queries were slow, and how large its
//! databases are.
//!
//! One look ([`look`]) takes one connection with Orbit's own login and asks a few short questions. Each has a few seconds, and after
//! one without an answer nothing more is asked. A look changes nothing on the server, and what it asks itself counts for nothing.
//!
//! The servers count slow queries in different ways, and each look adds what is new since the one before ([`Seen`]). No text of a query
//! and no name of a login is read: PostgreSQL and MySQL are asked for numbers by statement ID and digest only, and Valkey picks the
//! durations out of its slow log itself.

use std::collections::BTreeMap;
use std::io::{Error, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use orbit_proto::dashboard::databases::SLOW_SECONDS;
use serde::{Deserialize, Serialize};
use sqlx::{Connection as _, Row as _};
use tokio::time::{Instant, timeout, timeout_at};
use zeroize::Zeroizing;

use crate::server::Driver;
use crate::session;
use crate::valkey::{Client, Resp};

/// How long the login and each question may take.
const QUESTION: Duration = Duration::from_secs(3);
/// How long all sizes of a server may take together.
const SIZES: Duration = Duration::from_secs(20);
/// [`QUESTION`] as the servers take it, in milliseconds. The server ends a question by itself before nobody waits for it.
const QUESTION_MS: &str = "2500";
const SLOW_MS: f64 = SLOW_SECONDS as f64 * 1000.0;
/// The most slow statements that are followed on a PostgreSQL server: as many as `pg_stat_statements` keeps by default.
const MAX_STATEMENTS: usize = 5000;

/// A server and Orbit's own login there.
pub struct Target {
    pub driver: Driver,
    pub address: Ipv4Addr,
    pub port: u16,
    pub password: Zeroizing<String>,
}

/// What the slow queries of a server stood at. The next look takes the difference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "driver", rename_all = "snake_case")]
pub enum Seen {
    Pgsql {
        /// When that was, in seconds by the server's clock.
        at: f64,
        /// The statements that were ever slow, by their IDs.
        statements: BTreeMap<String, Sums>,
    },
    Mysql {
        /// How many were slow in each database, or in none.
        databases: BTreeMap<String, u64>,
    },
    Redis {
        /// This run of the server. Each begins with an empty log.
        run: String,
        /// The ID of the newest entry of its log, or -1.
        last: i64,
    },
}

/// What PostgreSQL adds up for one statement, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sums {
    calls: i64,
    total: f64,
    /// The sum of the squares.
    squares: f64,
    longest: f64,
}

impl Sums {
    const NONE: Self = Self {
        calls: 0,
        total: 0.0,
        squares: 0.0,
        longest: 0.0,
    };

    /// How many of the calls since `before` were slow.
    ///
    /// A single one is known exactly. Of several only the sums are. When slow calls make up most of the time, that many calls of the same
    /// length give these sums. Otherwise a call that took longer than any before is one, and others can hide among quick ones: the
    /// sums then say as much of many calls just below a second, so nothing is counted that may not have been.
    fn slow_since(&self, before: &Self) -> u64 {
        let calls = self.calls - before.calls;
        let (total, squares) = (self.total - before.total, self.squares - before.squares);
        if calls <= 0 || total < SLOW_MS {
            return 0;
        }
        if calls == 1 {
            return 1;
        }
        let most = (total / SLOW_MS).floor().min(calls as f64);
        if squares / total >= SLOW_MS {
            return (total * total / squares).round().clamp(1.0, most) as u64;
        }
        u64::from(self.longest >= SLOW_MS && self.longest > before.longest)
    }
}

/// The slow queries that ended since the look before.
#[derive(Debug, Clone, PartialEq)]
pub struct Slow {
    /// How many there were by database. What the server counts for no database is under no name.
    pub new: BTreeMap<String, u64>,
    /// Whether it tells them by database at all.
    pub by_database: bool,
    /// Whether it may have lost some of them.
    pub lost: bool,
    pub seen: Seen,
}

/// What one look found.
#[derive(Debug, Clone, PartialEq)]
pub struct Look {
    /// The connections beside the one of the look.
    pub connections: u64,
    pub limit: u64,
    /// `None` when the server does not tell them.
    pub slow: Option<Slow>,
    /// The bytes of each database that was asked about, `None` of one without an answer. After one that took too long nothing more was
    /// asked, so the rest is missing.
    pub sizes: BTreeMap<String, Option<u64>>,
}

/// Why a look found nothing. It never has the text of an error, which could quote a query or a login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The server refused the connection, or has none left.
    Refused,
    TimedOut,
    /// It gave no answer that can be read.
    Unreadable,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Refused => "the server refused the connection",
            Self::TimedOut => "the server took too long",
            Self::Unreadable => "the server gave no answer that can be read",
        })
    }
}

/// Looks at `target` once. `seen` is what the look before it found, and `sizes` the databases whose size is due.
///
/// # Errors
/// The server could not be asked about its connections.
pub async fn look(target: &Target, seen: Option<&Seen>, sizes: Vec<String>) -> Result<Look, Fault> {
    match target.driver {
        Driver::Pgsql => pgsql(target, seen, &sizes).await,
        Driver::Mysql => mysql(target, seen, &sizes).await,
        Driver::Redis => {
            let at = SocketAddr::from((target.address, target.port));
            let (password, seen) = (target.password.clone(), seen.cloned());
            let asked = tokio::task::spawn_blocking(move || redis(at, &password, seen.as_ref()));
            asked.await.map_err(|_| Fault::Unreadable)?
        }
    }
}

/// The answer to one question, unless it takes too long.
async fn answer<T>(question: impl Future<Output = Result<T, sqlx::Error>>) -> Result<T, Fault> {
    let answer = timeout(QUESTION, question).await;
    answer.map_err(|_| Fault::TimedOut)?.map_err(|error| {
        let code = error.as_database_error().and_then(|error| error.code());
        match (&error, code.as_deref()) {
            // What both servers say when they ended a question themselves, by its SQLSTATE and by MySQL's number.
            (_, Some("57014")) => Fault::TimedOut,
            _ if mysql_number(&error) == Some(3024) => Fault::TimedOut,
            (sqlx::Error::Io(error), _) if error.kind() == ErrorKind::TimedOut => Fault::TimedOut,
            _ => Fault::Unreadable,
        }
    })
}

fn mysql_number(error: &sqlx::Error) -> Option<u16> {
    let error = error.as_database_error()?;
    let error = error.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()?;
    Some(error.number())
}

async fn login<O: sqlx::ConnectOptions>(options: &O) -> Result<O::Connection, Fault>
where
    O::Connection: Sized,
{
    let login = timeout(QUESTION, options.connect()).await;
    login
        .map_err(|_| Fault::TimedOut)?
        .map_err(|_| Fault::Refused)
}

/// The sizes of `names`, each from one question, until one takes too long or the time is over.
async fn sizes<C>(
    connection: &mut C,
    names: &[String],
    ask: impl AsyncFn(&mut C, &str) -> Result<Option<i64>, Fault>,
) -> BTreeMap<String, Option<u64>> {
    let (until, mut found) = (Instant::now() + SIZES, BTreeMap::new());
    for name in names {
        let size = timeout_at(until, ask(connection, name)).await;
        let size = size.unwrap_or(Err(Fault::TimedOut));
        let bytes = size.ok().flatten().and_then(|size| size.try_into().ok());
        found.insert(name.clone(), bytes);
        if size == Err(Fault::TimedOut) {
            break;
        }
    }
    found
}

// ---- PostgreSQL ----

/// The clients, the limit, the time, and whether the server tells slow queries: `pg_stat_statements` has to be loaded at its start, and
/// its extension be there to read it.
const PG_CONNECTIONS: &str = "SELECT (SELECT count(*) FROM pg_catalog.pg_stat_activity \
        WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()), \
    current_setting('max_connections')::int8, \
    extract(epoch FROM statement_timestamp())::float8, \
    current_setting('shared_preload_libraries') ~ 'pg_stat_statements' \
        AND EXISTS (SELECT FROM pg_catalog.pg_extension WHERE extname = 'pg_stat_statements')";

/// Every statement that was ever slow, without its text: `false` leaves that in its file. `stats_since` is there from version 17 on.
const PG_STATEMENTS: &str = "SELECT concat_ws(':', s.userid, s.dbid, s.toplevel, s.queryid), \
    coalesce(d.datname::text, ''), s.calls, s.total_exec_time, s.max_exec_time, s.stddev_exec_time, \
    extract(epoch FROM (to_jsonb(s) ->> 'stats_since')::timestamptz)::float8 \
    FROM pg_stat_statements(false) s LEFT JOIN pg_catalog.pg_database d ON d.oid = s.dbid \
    WHERE s.max_exec_time >= $1 ORDER BY s.max_exec_time DESC LIMIT $2";

const PG_SIZE: &str =
    "SELECT pg_database_size(oid) FROM pg_catalog.pg_database WHERE datname = $1::name";

async fn pgsql(target: &Target, seen: Option<&Seen>, names: &[String]) -> Result<Look, Fault> {
    let admin = session::Admin::new(target.address, target.port, &target.password);
    // The statements of a look are no queries of anybody.
    let options = admin
        .pg_options("postgres", Some(QUESTION_MS))
        .options([(concat!("pg_stat_statements", ".track"), "none")]);
    let mut connection = login(&options).await?;
    let row = sqlx::query(PG_CONNECTIONS).fetch_one(&mut connection);
    let row = answer(row).await?;
    let unreadable = |_| Fault::Unreadable;
    let number = |at| {
        let number: i64 = row.try_get(at).map_err(unreadable)?;
        u64::try_from(number).map_err(|_| Fault::Unreadable)
    };
    let mut look = Look {
        connections: number(0)?,
        limit: number(1)?,
        slow: None,
        sizes: BTreeMap::new(),
    };
    let now: f64 = row.try_get(2).map_err(unreadable)?;
    let mut answered = true;
    if row.try_get(3).map_err(unreadable)? {
        match pg_slow(&mut connection, seen, now).await {
            Ok(slow) => look.slow = Some(slow),
            Err(fault) => answered = fault != Fault::TimedOut,
        }
    }
    if answered {
        look.sizes = sizes(&mut connection, names, async |connection, name| {
            let size = sqlx::query_scalar(PG_SIZE).bind(name);
            answer(size.fetch_optional(connection)).await
        })
        .await;
    }
    let _ = timeout(QUESTION, connection.close()).await;
    Ok(look)
}

/// A statement that was ever slow: its database, its sums, and since when it has them.
type Statement = (String, Sums, Option<f64>);

async fn pg_slow(
    connection: &mut sqlx::PgConnection,
    seen: Option<&Seen>,
    now: f64,
) -> Result<Slow, Fault> {
    let rows = sqlx::query(PG_STATEMENTS)
        .bind(SLOW_MS)
        .bind(MAX_STATEMENTS as i64);
    let rows = answer(rows.fetch_all(connection)).await?;
    let read = |row: &sqlx::postgres::PgRow| -> Result<(String, Statement), sqlx::Error> {
        let (calls, total): (i64, f64) = (row.try_get(2)?, row.try_get(3)?);
        let deviation: f64 = row.try_get(5)?;
        let sums = Sums {
            calls,
            total,
            squares: (deviation * deviation).mul_add(calls as f64, total * total / calls as f64),
            longest: row.try_get(4)?,
        };
        Ok((row.try_get(0)?, (row.try_get(1)?, sums, row.try_get(6)?)))
    };
    let statements = rows.iter().map(read).collect::<Result<_, _>>();
    let statements = statements.map_err(|_| Fault::Unreadable)?;
    Ok(pg_new(statements, seen, now))
}

/// What is new in `statements` since `seen`. One that was not there then was never slow before, or is new itself.
fn pg_new(statements: BTreeMap<String, Statement>, seen: Option<&Seen>, now: f64) -> Slow {
    let before = match seen {
        Some(Seen::Pgsql { at, statements }) => Some((*at, statements)),
        _ => None,
    };
    let mut new = BTreeMap::new();
    for (id, (database, sums, since)) in &statements {
        let Some((at, before)) = before else { break };
        let own = before.get(id).filter(|own| own.calls <= sums.calls);
        // A statement begins again when its numbers were reset, or when it was forgotten for a while.
        let again = since.is_some_and(|since| since >= at);
        let slow = match own.filter(|_| !again) {
            Some(own) => sums.slow_since(own),
            // It has at least the one that made it slow, also among so many quick ones that the sums do not show it.
            None => sums.slow_since(&Sums::NONE).max(1),
        };
        if slow > 0 {
            *new.entry(database.clone()).or_default() += slow;
        }
    }
    let kept = statements.into_iter().map(|(id, (_, sums, _))| (id, sums));
    Slow {
        new,
        by_database: true,
        lost: false,
        seen: Seen::Pgsql {
            at: now,
            statements: kept.collect(),
        },
    }
}

// ---- MySQL ----

/// The schema that a look is in. Nobody else has anything to do there, so what it has is the looks' own.
const MY_OWN: &str = "performance_schema";

const MY_LIMITS: &str = "SET SESSION max_execution_time = 2500, SESSION lock_wait_timeout = 2, SESSION innodb_lock_wait_timeout = 2";

/// The clients, the limit, and whether the server tells slow queries: it does while it digests statements.
const MY_CONNECTIONS: &str = "SELECT (SELECT CAST(VARIABLE_VALUE AS SIGNED) FROM performance_schema.global_status \
        WHERE VARIABLE_NAME = 'Threads_connected'), \
    CAST(@@GLOBAL.max_connections AS SIGNED), \
    CAST(@@GLOBAL.performance_schema AND EXISTS (SELECT 1 FROM performance_schema.setup_consumers \
        WHERE NAME = 'statements_digest' AND ENABLED = 'YES') AS SIGNED)";

/// How many statements of each schema took a second or longer. The histogram has a step at exactly that, and is read only for the digests
/// that were ever slow: it has 450 steps for each.
const MY_STATEMENTS: &str = "SELECT CAST(COALESCE(s.SCHEMA_NAME, '') AS CHAR), CAST(SUM(h.COUNT_BUCKET) AS SIGNED) \
    FROM performance_schema.events_statements_summary_by_digest s \
    STRAIGHT_JOIN performance_schema.events_statements_histogram_by_digest h \
        ON h.SCHEMA_NAME <=> s.SCHEMA_NAME AND h.DIGEST <=> s.DIGEST \
    WHERE s.MAX_TIMER_WAIT >= ? AND h.BUCKET_TIMER_LOW >= ? \
        AND NOT (s.SCHEMA_NAME <=> 'performance_schema') GROUP BY 1";

/// The files of a schema's tables. Its name has only characters that stand for themselves in them.
const MY_SIZE: &str = "SELECT CAST((SELECT COALESCE(SUM(FILE_SIZE), 0) FROM information_schema.INNODB_TABLESPACES \
        WHERE SUBSTRING_INDEX(NAME, '/', 1) = ?) AS SIGNED) \
    FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?";

async fn mysql(target: &Target, seen: Option<&Seen>, names: &[String]) -> Result<Look, Fault> {
    let admin = session::Admin::new(target.address, target.port, &target.password);
    let mut connection = login(&admin.my_options(MY_OWN)).await?;
    answer(sqlx::raw_sql(MY_LIMITS).execute(&mut connection)).await?;
    let row = sqlx::query_as::<_, (i64, i64, i64)>(MY_CONNECTIONS);
    let (connected, limit, tells) = answer(row.fetch_one(&mut connection)).await?;
    let number = |number: i64| u64::try_from(number).map_err(|_| Fault::Unreadable);
    let mut look = Look {
        connections: number(connected)?.saturating_sub(1),
        limit: number(limit)?,
        slow: None,
        sizes: BTreeMap::new(),
    };
    let mut answered = true;
    if tells != 0 {
        let picoseconds = i64::from(SLOW_SECONDS) * 1_000_000_000_000;
        let rows = sqlx::query_as::<_, (String, i64)>(MY_STATEMENTS)
            .bind(picoseconds)
            .bind(picoseconds);
        match answer(rows.fetch_all(&mut connection)).await {
            Ok(rows) => {
                let rows = rows.into_iter();
                let all = rows.filter_map(|(name, all)| Some((name, u64::try_from(all).ok()?)));
                look.slow = Some(my_new(all.collect(), seen));
            }
            Err(fault) => answered = fault != Fault::TimedOut,
        }
    }
    if answered {
        look.sizes = sizes(&mut connection, names, async |connection, name| {
            let size = sqlx::query_scalar(MY_SIZE).bind(name).bind(name);
            answer(size.fetch_optional(connection)).await
        })
        .await;
    }
    let _ = timeout(QUESTION, connection.close()).await;
    Ok(look)
}

/// What is new in `databases` since `seen`. A server that started again counts from zero.
fn my_new(databases: BTreeMap<String, u64>, seen: Option<&Seen>) -> Slow {
    let before = match seen {
        Some(Seen::Mysql { databases }) => Some(databases),
        _ => None,
    };
    let new = databases.iter().filter_map(|(name, all)| {
        let before = before?.get(name).copied().unwrap_or(0);
        let new = if before <= *all { all - before } else { *all };
        (new > 0).then(|| (name.clone(), new))
    });
    Slow {
        new: new.collect(),
        by_database: true,
        lost: false,
        seen: Seen::Mysql { databases },
    }
}

// ---- Valkey ----

/// The ID and the microseconds of each entry of the slow log. The rest of an entry is the command with its values, which stays there.
const REDIS_LOG: &str = "local found = {} \
    for at, entry in ipairs(redis.call('SLOWLOG', 'GET', 1000)) do found[at] = {entry[1], entry[3]} end \
    return found";

fn redis(at: SocketAddr, password: &str, seen: Option<&Seen>) -> Result<Look, Fault> {
    let fault = |error: &Error| match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => Fault::TimedOut,
        _ => Fault::Refused,
    };
    let stream = std::net::TcpStream::connect_timeout(&at, QUESTION).map_err(|e| fault(&e))?;
    let client = Client::over(stream, QUESTION).map_err(|e| fault(&e))?;
    let mut client = client;
    match client.command(&["AUTH", "default", password]) {
        Ok(Resp::Ok) => {}
        // One without any client left says so instead.
        Ok(_) => return Err(Fault::Refused),
        Err(_) => return Err(Fault::TimedOut),
    }
    // The client does not tell a late answer from a broken one. Either way nothing more is asked.
    let mut ask = |command: &[&str]| client.command(command).map_err(|_| Fault::TimedOut);
    let info = ask(&["INFO", "server", "clients"])?;
    let info = info.as_str().ok_or(Fault::Unreadable)?;
    let settings = ask(&["CONFIG", "GET", "maxclients", "slowlog-*"])?;
    let setting = |name: &str| {
        let Resp::Array(all) = &settings else {
            return None;
        };
        let mut all = all.chunks(2);
        let own = all.find(|pair| pair[0].as_str() == Some(name))?;
        own.get(1)?.as_str()?.parse::<i64>().ok()
    };
    let fact = |name: &str| {
        let line = info.lines().find_map(|line| line.strip_prefix(name));
        line.and_then(|rest| Some(rest.strip_prefix(':')?.trim().to_owned()))
    };
    let connected = fact("connected_clients").and_then(|n| n.parse::<u64>().ok());
    let limit = setting("maxclients").and_then(|n| u64::try_from(n).ok());
    let mut look = Look {
        connections: connected.ok_or(Fault::Unreadable)?.saturating_sub(1),
        limit: limit.ok_or(Fault::Unreadable)?,
        slow: None,
        sizes: BTreeMap::new(),
    };
    let slow = i64::from(SLOW_SECONDS) * 1_000_000;
    let logs = setting("slowlog-log-slower-than").is_some_and(|from| (0..=slow).contains(&from));
    let room = setting("slowlog-max-len").unwrap_or(0);
    if let Some(run) = fact("run_id").filter(|_| logs && room > 0)
        && let Ok(log) = ask(&["EVAL_RO", REDIS_LOG, "0"])
        && let Some(entries) = entries(&log)
    {
        look.slow = Some(redis_new(&entries, run, seen));
    }
    Ok(look)
}

/// The ID and the microseconds of each entry, the newest one first.
fn entries(log: &Resp) -> Option<Vec<(i64, i64)>> {
    let Resp::Array(log) = log else { return None };
    let entries = log.iter().map(|entry| match entry {
        Resp::Array(entry) => match entry[..] {
            [Resp::Int(id), Resp::Int(took)] => Some((id, took)),
            _ => None,
        },
        _ => None,
    });
    entries.collect()
}

fn redis_new(entries: &[(i64, i64)], run: String, seen: Option<&Seen>) -> Slow {
    let before = match seen {
        Some(Seen::Redis { run: own, last }) if *own == run => Some(*last),
        // All that a new run has is new.
        Some(Seen::Redis { .. }) => Some(-1),
        _ => None,
    };
    let last = entries.iter().map(|(id, _)| *id).max();
    let mut slow = Slow {
        new: BTreeMap::new(),
        by_database: false,
        lost: false,
        seen: Seen::Redis {
            run,
            last: last.or(before).unwrap_or(-1),
        },
    };
    if let (Some(before), Some(last)) = (before, last) {
        let fresh = entries.iter().filter(|(id, _)| *id > before);
        let (fresh, all): (Vec<_>, _) = (fresh.collect(), last - before);
        // The log drops its oldest entries when it is full.
        slow.lost = i64::try_from(fresh.len()).is_ok_and(|kept| kept < all);
        let limit = i64::from(SLOW_SECONDS) * 1_000_000;
        let count = fresh.iter().filter(|(_, took)| *took >= limit).count() as u64;
        if count > 0 {
            slow.new.insert(String::new(), count);
        }
    }
    slow
}

#[cfg(test)]
mod tests;
