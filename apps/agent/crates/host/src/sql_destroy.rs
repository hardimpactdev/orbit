//! Removal of one managed database connection for `database.destroy`: its databases and the users it alone records, on one
//! exact PostgreSQL or MySQL container run, through sqlx.
//!
//! The read classifies every name before anything is dropped. A user is Orbit's only when it is plain: the owner also
//! carries this connection's create tag unless the Gateway adopted it, and a recorded extra user has REPLICATION only when
//! its record says so. A database is Orbit's only when that owner is, and the owner holds it (PostgreSQL's `datdba`,
//! MySQL's grant). Anything else is foreign and is never dropped: a created connection refuses the removal
//! (`database.ownership_unproven`), and a connection whose create never succeeded keeps the foreign names and goes.
//!
//! The drop binds each PostgreSQL database and role to the OID the read saw. Each database is closed to new clients first,
//! with its original `ALLOW_CONNECTIONS` journaled by OID in the table the order names; any failure with a
//! known outcome, a timeout included, gives each surviving database its journaled value back. MySQL has no OIDs, so the drop
//! repeats the whole classification in its own session right before each `DROP`.

use std::collections::BTreeSet;

use super::*;

/// The extra time a drop may take for many databases, after the attach's budget.
const DROP_EXTRA: Duration = Duration::from_secs(30);
/// The time the restore of the connection fence may take after a failed drop.
const RESTORE_BUDGET: Duration = Duration::from_secs(15);
/// The table, named by the order, that keeps each fenced database's original `ALLOW_CONNECTIONS` by OID.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Journal {
    schema: String,
    table: String,
}

impl Journal {
    fn validate(&self) -> Result<(), Failure> {
        if identifier(&self.schema, 63) && identifier(&self.table, 63) {
            Ok(())
        } else {
            Err(invalid("the fence journal is not two plain identifiers"))
        }
    }

    /// The quoted table, from validated identifiers.
    fn table(&self) -> String {
        format!("\"{}\".\"{}\"", self.schema, self.table)
    }

    /// `to_regclass`'s argument for the table.
    fn regclass(&self) -> String {
        format!("'\"{}\".\"{}\"'", self.schema, self.table)
    }
}

/// One recorded extra user of the connection.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Recorded {
    name: String,
    #[serde(default)]
    replication: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    run: Endpoint,
    driver: Driver,
    owner: String,
    #[serde(default)]
    users: Vec<Recorded>,
    /// The users to drop: the owner and extra users no other connection on the server records.
    drop: Vec<String>,
    databases: Vec<String>,
    #[serde(default)]
    test_prefix: Option<String>,
    #[serde(default)]
    attempts: Vec<String>,
    #[serde(default, rename = "adopt_owner", deserialize_with = "adopt_owner")]
    claim: Claim,
    /// The connection was created once: a foreign name refuses the removal instead of being kept.
    strict: bool,
    journal: Journal,
    #[serde(rename = "sealed")]
    _sealed: String,
}

/// A name the read found Orbit's, with its PostgreSQL OID.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Bound {
    name: String,
    #[serde(default)]
    oid: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DropInput {
    run: Endpoint,
    driver: Driver,
    server: String,
    owner: String,
    /// PostgreSQL: the owner's OID as the read saw it; each database to drop must still be its.
    #[serde(default)]
    owner_oid: Option<i64>,
    #[serde(default)]
    users: Vec<Recorded>,
    databases: Vec<Bound>,
    /// The users to drop, each Orbit's.
    drop: Vec<Bound>,
    /// Orbit's users that stay (a shared owner): MySQL takes back their grants on the dropped names.
    #[serde(default)]
    keep: Vec<String>,
    journal: Journal,
    #[serde(default)]
    test_prefix: Option<String>,
    #[serde(default)]
    attempts: Vec<String>,
    #[serde(default, rename = "adopt_owner", deserialize_with = "adopt_owner")]
    claim: Claim,
    #[serde(rename = "sealed")]
    _sealed: String,
}

/// What the server holds under one user name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Account {
    oid: Option<i64>,
    tag: Option<String>,
    /// Superuser, create-database, create-role or row-security bypass rights (MySQL: SUPER, CREATE USER or GRANT OPTION).
    elevated: bool,
    replication: bool,
    /// MySQL: an account of the name at a host other than `%`.
    elsewhere: bool,
}

/// How a user is judged: the owner by its tag or adoption, an extra user by its recorded REPLICATION.
#[derive(Debug, Clone, Copy)]
enum Rule<'a> {
    Owner { attempts: &'a [String], claim: Claim },
    Extra { replication: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Absent,
    Own,
    Foreign,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Own => "own",
            Self::Foreign => "foreign",
        }
    }
}

/// Whether an existing account is Orbit's under `rule`.
fn accepted(driver: Driver, name: &str, account: &Account, rule: Rule<'_>) -> bool {
    let plain = !reserved(driver, name)
        && !account.elevated
        && !account.elsewhere;
    match rule {
        Rule::Owner { attempts, claim } => {
            plain
                && !account.replication
                && (claim == Claim::Adopted
                    || account.tag.as_deref().is_some_and(|tag| attempts.iter().any(|attempt| attempt == tag)))
        }
        Rule::Extra { replication } => plain && (replication || !account.replication),
    }
}

fn classify_account(driver: Driver, name: &str, account: Option<&Account>, rule: Rule<'_>) -> State {
    match account {
        None => State::Absent,
        Some(account) if accepted(driver, name, account, rule) => State::Own,
        Some(_) => State::Foreign,
    }
}

impl Session {
    async fn account(&mut self, name: &str) -> Result<Option<Account>, Failure> {
        let elsewhere = self.owner_elsewhere(name).await?;
        match self {
            Self::Pg(connection) => sqlx::query_as::<_, (i64, Option<String>, bool, bool, bool, bool, bool)>(
                "SELECT oid::bigint, shobj_description(oid, 'pg_authid'), rolsuper, rolcreatedb, rolcreaterole,
                        rolreplication, rolbypassrls
                 FROM pg_catalog.pg_authid WHERE rolname = $1::name",
            )
            .bind(name)
            .fetch_optional(connection)
            .await
            .map(|row| {
                row.map(|(oid, tag, superuser, createdb, createrole, replication, bypassrls)| Account {
                    oid: Some(oid),
                    tag,
                    elevated: superuser || createdb || createrole || bypassrls,
                    replication,
                    elsewhere: false,
                })
            })
            .map_err(|_| query_failed()),
            Self::My(connection) => {
                let row = sqlx::query_as::<_, (i64, i64, i64)>(
                    "SELECT CAST(Super_priv = 'Y' AS SIGNED), CAST(Create_user_priv = 'Y' OR Grant_priv = 'Y' AS SIGNED),
                            CAST(Repl_slave_priv = 'Y' AS SIGNED)
                     FROM mysql.user WHERE User = ? AND Host = '%'",
                )
                .bind(name)
                .fetch_optional(&mut *connection)
                .await
                .map_err(|_| query_failed())?;
                let Some((superuser, createrole, replication)) = row else {
                    return Ok(None);
                };
                let tag = sqlx::query_scalar::<_, Option<String>>(
                    "SELECT JSON_UNQUOTE(JSON_EXTRACT(ATTRIBUTE, '$.attempt')) FROM information_schema.USER_ATTRIBUTES
                     WHERE USER = ? AND HOST = '%'",
                )
                .bind(name)
                .fetch_optional(&mut *connection)
                .await
                .map_err(|_| query_failed())?
                .flatten();
                Ok(Some(Account {
                    oid: None,
                    tag,
                    elevated: superuser == 1 || createrole == 1,
                    replication: replication == 1,
                    elsewhere,
                }))
            }
        }
    }

    /// PostgreSQL: the database's OID, its owner's OID and whether it takes connections.
    async fn pg_database(&mut self, name: &str) -> Result<Option<(i64, i64, bool)>, Failure> {
        let Self::Pg(connection) = self else {
            return Err(query_failed());
        };
        sqlx::query_as::<_, (i64, i64, bool)>(
            "SELECT oid::bigint, datdba::bigint, datallowconn FROM pg_catalog.pg_database WHERE datname = $1::name",
        )
        .bind(name)
        .fetch_optional(connection)
        .await
        .map_err(|_| query_failed())
    }

    /// PostgreSQL: whether the removal journal holds a row for this database OID.
    async fn journaled(&mut self, journal: &Journal, oid: i64) -> Result<bool, Failure> {
        let Self::Pg(connection) = self else {
            return Err(query_failed());
        };
        let exists: bool = sqlx::query_scalar(AssertSqlSafe(format!("SELECT to_regclass({}) IS NOT NULL", journal.regclass())))
            .fetch_one(&mut *connection)
            .await
            .map_err(|_| query_failed())?;
        if !exists {
            return Ok(false);
        }
        sqlx::query_scalar::<_, i64>(AssertSqlSafe(format!(
            "SELECT count(*) FROM {} WHERE oid = $1::bigint::oid",
            journal.table()
        )))
        .bind(oid)
        .fetch_one(connection)
        .await
        .map(|count| count > 0)
        .map_err(|_| query_failed())
    }

    /// MySQL: whether the schema exists.
    async fn my_schema(&mut self, name: &str) -> Result<bool, Failure> {
        let Self::My(connection) = self else {
            return Err(query_failed());
        };
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?")
            .bind(name)
            .fetch_one(connection)
            .await
            .map(|count| count > 0)
            .map_err(|_| query_failed())
    }

    /// MySQL: the owner holds the database through its own grant, or through the recorded test prefix's grant.
    async fn my_held(&mut self, name: &str, owner: &str, prefix: Option<&str>) -> Result<bool, Failure> {
        let Self::My(connection) = self else {
            return Err(query_failed());
        };
        if mysql_granted(connection, owner, &crate::mysql::escape_grant_database(name)).await? {
            return Ok(true);
        }
        match prefix {
            Some(prefix) if name.starts_with(prefix) => {
                mysql_granted(connection, owner, &format!("{}%", crate::mysql::escape_grant_database(prefix))).await
            }
            _ => Ok(false),
        }
    }

    /// Anything that still uses the databases or the users to drop: sessions, replication, prepared transactions,
    /// subscriptions and the users' dependencies outside those databases (PostgreSQL); sessions, metadata locks, the users'
    /// definers and foreign keys from outside (MySQL).
    async fn blocked(&mut self, databases: &[String], users: &[Bound]) -> Result<bool, Failure> {
        match self {
            Self::Pg(connection) => {
                let roles: Vec<i64> = users.iter().filter_map(|user| user.oid).collect();
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM (
                        SELECT 1 FROM pg_catalog.pg_stat_activity WHERE datname = ANY($1::name[]) AND pid <> pg_backend_pid()
                        UNION ALL SELECT 1 FROM pg_catalog.pg_replication_slots WHERE database = ANY($1::name[])
                        UNION ALL SELECT 1 FROM pg_catalog.pg_prepared_xacts WHERE database = ANY($1::name[])
                        UNION ALL SELECT 1 FROM pg_catalog.pg_subscription s JOIN pg_catalog.pg_database d ON d.oid = s.subdbid
                            WHERE d.datname = ANY($1::name[])
                        UNION ALL SELECT 1 FROM pg_catalog.pg_shdepend dep
                            LEFT JOIN pg_catalog.pg_database d ON d.oid = dep.dbid
                            WHERE dep.refclassid = 'pg_catalog.pg_authid'::regclass AND dep.refobjid::bigint = ANY($2)
                            AND NOT (dep.dbid <> 0 AND d.datname = ANY($1::name[]))
                            AND NOT (dep.dbid = 0 AND dep.classid = 'pg_catalog.pg_database'::regclass
                                AND dep.objid IN (SELECT oid FROM pg_catalog.pg_database WHERE datname = ANY($1::name[])))
                    ) blockers",
                )
                .bind(databases)
                .bind(roles)
                .fetch_one(connection)
                .await
                .map(|count| count > 0)
                .map_err(|_| query_failed())
            }
            Self::My(connection) => {
                let sql = mysql_blockers(databases, users);
                if sql.is_empty() {
                    return Ok(false);
                }
                sqlx::query_scalar::<_, i64>(AssertSqlSafe(sql))
                    .fetch_one(connection)
                    .await
                    .map(|count| count > 0)
                    .map_err(|_| query_failed())
            }
        }
    }
}

/// A list of validated identifiers as SQL string literals.
fn literals(names: impl IntoIterator<Item = String>) -> String {
    names.into_iter().map(|name| format!("'{name}'")).collect::<Vec<_>>().join(",")
}

/// MySQL's blocker read over validated identifiers; empty when there is nothing to check.
fn mysql_blockers(databases: &[String], users: &[Bound]) -> String {
    let mut parts = Vec::new();
    let names = literals(databases.iter().cloned());
    let outside = |column: &str| {
        if databases.is_empty() {
            String::new()
        } else {
            format!(" AND {column} NOT IN ({names})")
        }
    };
    if !databases.is_empty() {
        parts.push(format!(
            "SELECT 1 FROM information_schema.PROCESSLIST WHERE DB IN ({names}) AND ID <> CONNECTION_ID()"
        ));
        parts.push(format!(
            "SELECT 1 FROM performance_schema.metadata_locks locks LEFT JOIN performance_schema.threads threads \
             ON threads.THREAD_ID = locks.OWNER_THREAD_ID WHERE locks.OBJECT_SCHEMA IN ({names}) \
             AND (threads.PROCESSLIST_ID IS NULL OR threads.PROCESSLIST_ID <> CONNECTION_ID())"
        ));
        parts.push(format!(
            "SELECT 1 FROM information_schema.KEY_COLUMN_USAGE WHERE REFERENCED_TABLE_SCHEMA IN ({names}){}",
            outside("TABLE_SCHEMA")
        ));
    }
    if !users.is_empty() {
        let definers = literals(users.iter().map(|user| format!("{}@%", user.name)));
        for (table, schema) in [
            ("VIEWS", "TABLE_SCHEMA"),
            ("ROUTINES", "ROUTINE_SCHEMA"),
            ("TRIGGERS", "TRIGGER_SCHEMA"),
            ("EVENTS", "EVENT_SCHEMA"),
        ] {
            parts.push(format!(
                "SELECT 1 FROM information_schema.{table} WHERE DEFINER IN ({definers}){}",
                outside(schema)
            ));
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("SELECT COUNT(*) FROM ({}) blockers", parts.join(" UNION ALL "))
}

/// The classification of every name, before any drop.
struct Classified {
    owner: (State, Option<Account>),
    users: Vec<(String, State, Option<i64>)>,
    databases: Vec<(String, State, Option<i64>)>,
}

impl Classified {
    fn foreign(&self, owner: &str) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        if self.owner.0 == State::Foreign {
            names.push(owner.to_owned());
        }
        names.extend(self.users.iter().filter(|(_, state, _)| *state == State::Foreign).map(|(name, ..)| name.clone()));
        names.extend(self.databases.iter().filter(|(_, state, _)| *state == State::Foreign).map(|(name, ..)| name.clone()));
        names
    }
}

struct Plan<'a> {
    driver: Driver,
    owner: &'a str,
    users: &'a [Recorded],
    databases: &'a [String],
    prefix: Option<&'a str>,
    attempts: &'a [String],
    claim: Claim,
}

async fn classify(session: &mut Session, plan: &Plan<'_>) -> Result<Classified, Failure> {
    let rule = Rule::Owner { attempts: plan.attempts, claim: plan.claim };
    let found = session.account(plan.owner).await?;
    let owner = classify_account(plan.driver, plan.owner, found.as_ref(), rule);
    let mut users = Vec::with_capacity(plan.users.len());
    for user in plan.users {
        let account = session.account(&user.name).await?;
        let state = classify_account(plan.driver, &user.name, account.as_ref(), Rule::Extra { replication: user.replication });
        users.push((user.name.clone(), state, account.and_then(|account| account.oid)));
    }
    let mut databases = Vec::with_capacity(plan.databases.len());
    for name in plan.databases {
        let entry = match plan.driver {
            Driver::Pgsql => match session.pg_database(name).await? {
                None => (State::Absent, None),
                Some((oid, owner_oid, _)) => {
                    let own = owner == State::Own && found.as_ref().and_then(|account| account.oid) == Some(owner_oid);
                    (if own { State::Own } else { State::Foreign }, Some(oid))
                }
            },
            Driver::Mysql => {
                if !session.my_schema(name).await? {
                    (State::Absent, None)
                } else if owner == State::Own && session.my_held(name, plan.owner, plan.prefix).await? {
                    (State::Own, None)
                } else {
                    (State::Foreign, None)
                }
            }
        };
        databases.push((name.clone(), entry.0, entry.1));
    }
    Ok(Classified { owner: (owner, found), users, databases })
}

fn validate_user(driver: Driver, name: &str) -> Result<(), Failure> {
    if identifier(name, driver.owner_max()) {
        Ok(())
    } else {
        Err(invalid("a user name is not a plain identifier"))
    }
}

fn validate_attempts(attempts: &[String]) -> Result<(), Failure> {
    attempts.iter().try_for_each(|attempt| attempt_tag(attempt).map(drop))
}

/// Reads the server identity and classifies the owner, the recorded users and the planned databases. A created connection
/// with a foreign name answers `refused: database.ownership_unproven` with the names; anything that still uses what would
/// be dropped is `database.in_use`.
///
/// # Errors
///
/// The input, run, login or reads could not be verified, or something uses the names to drop.
pub fn database_removal_read(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: ReadInput = database_run::input(order)?;
    validate_user(input.driver, &input.owner)?;
    input.users.iter().try_for_each(|user| validate_user(input.driver, &user.name))?;
    validate_databases(input.driver, &input.databases)?;
    validate_attempts(&input.attempts)?;
    let prefix = input.test_prefix.as_deref().map(|prefix| validate_prefix(input.driver, prefix)).transpose()?;
    input.journal.validate()?;
    let known: BTreeSet<&str> =
        std::iter::once(input.owner.as_str()).chain(input.users.iter().map(|user| user.name.as_str())).collect();
    if input.drop.iter().any(|name| !known.contains(name.as_str())) {
        return Err(invalid("a user to drop is not one the connection records"));
    }
    let admin: Admin = database_run::secret(order, key)?;
    let exact = Exact::attach(&input.run, input.driver)?;
    within(exact.deadline, async {
        let mut session = Session::admin(&exact, input.driver, &admin.password, None).await?;
        let server = session.identity().await?;
        let plan = Plan {
            driver: input.driver,
            owner: &input.owner,
            users: &input.users,
            databases: &input.databases,
            prefix,
            attempts: &input.attempts,
            claim: input.claim,
        };
        let found = classify(&mut session, &plan).await?;
        let foreign = found.foreign(&input.owner);
        if input.strict && !foreign.is_empty() {
            session.close().await;
            exact.check()?;
            return Ok(json!({"server": server, "refused": "database.ownership_unproven", "foreign": foreign}));
        }
        let mut databases = Vec::with_capacity(found.databases.len());
        let mut own_databases = Vec::new();
        for (name, state, oid) in &found.databases {
            if *state == State::Own {
                own_databases.push(name.clone());
            }
            let mut entry = json!({"name": name, "state": state.as_str()});
            if *state == State::Own {
                entry["oid"] = json!(oid);
                if let Some(oid) = oid {
                    entry["fenced"] = json!(session.journaled(&input.journal, *oid).await?);
                }
            }
            databases.push(entry);
        }
        let mut users = vec![json!({"name": input.owner, "state": found.owner.0.as_str(),
            "oid": found.owner.1.as_ref().and_then(|account| account.oid), "drop": input.drop.contains(&input.owner)})];
        users.extend(found.users.iter().map(|(name, state, oid)| {
            json!({"name": name, "state": state.as_str(), "oid": oid, "drop": input.drop.contains(name)})
        }));
        let dropping: Vec<Bound> = users
            .iter()
            .filter(|user| user["state"] == "own" && user["drop"] == true)
            .map(|user| Bound { name: user["name"].as_str().unwrap_or_default().to_owned(), oid: user["oid"].as_i64() })
            .collect();
        if session.blocked(&own_databases, &dropping).await? {
            session.close().await;
            return Err(in_use());
        }
        session.close().await;
        exact.check()?;
        Ok(json!({"server": server, "databases": databases, "users": users, "foreign": foreign}))
    })
}

/// Drops the databases and users the read found Orbit's, each bound again to what the read saw: PostgreSQL by OID behind a
/// journaled connection fence, MySQL by repeating the classification in the drop session. A failure with a known outcome,
/// a timeout included, restores the fence of each database that survives.
///
/// # Errors
///
/// The input, run or identities could not be verified, something uses a name (`database.in_use`), a name remains
/// (`database.destroy_incomplete`), or the outcome is unknown.
pub fn database_removal_drop(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: DropInput = database_run::input(order)?;
    validate_user(input.driver, &input.owner)?;
    input.users.iter().try_for_each(|user| validate_user(input.driver, &user.name))?;
    input.drop.iter().try_for_each(|user| validate_user(input.driver, &user.name))?;
    input.keep.iter().try_for_each(|user| validate_user(input.driver, user))?;
    let names: Vec<String> = input.databases.iter().map(|database| database.name.clone()).collect();
    validate_databases(input.driver, &names)?;
    validate_attempts(&input.attempts)?;
    input.journal.validate()?;
    let prefix = input.test_prefix.as_deref().map(|prefix| validate_prefix(input.driver, prefix)).transpose()?;
    if input.driver == Driver::Pgsql
        && (input.databases.iter().chain(&input.drop).any(|bound| bound.oid.is_none_or(|oid| oid <= 0))
            || (!input.databases.is_empty() && input.owner_oid.is_none_or(|oid| oid <= 0)))
    {
        return Err(invalid("a PostgreSQL name is not bound to its OID"));
    }
    let admin: Admin = database_run::secret(order, key)?;
    let mut exact = Exact::attach(&input.run, input.driver)?;
    exact.deadline += DROP_EXTRA;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|_| query_failed())?;
    let mut fenced: Vec<(String, i64)> = Vec::new();
    let outcome = runtime.block_on(async {
        tokio::time::timeout_at(exact.deadline.into(), drop_all(&exact, &input, prefix, &admin.password, &mut fenced))
            .await
            .unwrap_or_else(|_| Err(unknown()))
    });
    match outcome {
        Ok(()) => {
            exact.check().map_err(|_| unknown())?;
            Ok(json!({"server": input.server, "databases": names,
                "users": input.drop.iter().map(|user| &user.name).collect::<Vec<_>>()}))
        }
        Err(failure) if fenced.is_empty() => Err(failure),
        Err(failure) => {
            let deadline = Instant::now() + RESTORE_BUDGET;
            let restored = runtime.block_on(async {
                tokio::time::timeout_at(deadline.into(), restore(&exact, &admin.password, &input.journal, &fenced))
                    .await
                    .unwrap_or_else(|_| Err(unknown()))
            });
            restored.map_err(|_| unknown())?;
            Err(failure)
        }
    }
}

async fn drop_all(
    exact: &Exact<'_>,
    input: &DropInput,
    prefix: Option<&str>,
    password: &str,
    fenced: &mut Vec<(String, i64)>,
) -> Result<(), Failure> {
    let mut session = Session::admin(exact, input.driver, password, None).await?;
    if session.identity().await? != input.server {
        return Err(stale());
    }
    let result = match input.driver {
        Driver::Pgsql => drop_pg(&mut session, input, fenced).await,
        Driver::Mysql => drop_mysql(&mut session, input, prefix).await,
    };
    session.close().await;
    result
}

/// PostgreSQL: fence, check and drop each database by OID, then each user by OID, then prove each is gone.
async fn drop_pg(session: &mut Session, input: &DropInput, fenced: &mut Vec<(String, i64)>) -> Result<(), Failure> {
    let owner = session.account(&input.owner).await?;
    if !input.databases.is_empty()
        && owner.as_ref().is_some_and(|account| {
            account.oid != input.owner_oid
                || !accepted(Driver::Pgsql, &input.owner, account, rule_for(input, &input.owner))
        })
    {
        return Err(stale());
    }
    for database in &input.databases {
        let expected = database.oid.ok_or_else(stale)?;
        let Some((oid, owner_oid, _)) = session.pg_database(&database.name).await? else {
            continue;
        };
        if oid != expected || owner.as_ref().and_then(|account| account.oid) != Some(owner_oid) {
            return Err(stale());
        }
        // Listed before the fence runs: a timeout right after its commit still restores this database.
        fenced.push((database.name.clone(), oid));
        session.execute(pg_fence_sql(&input.journal, &database.name, oid)).await?;
        if session.blocked(std::slice::from_ref(&database.name), &[]).await? {
            return Err(in_use());
        }
        session.drop_object(format!("DROP DATABASE \"{}\"", database.name)).await?;
        if session.pg_database(&database.name).await?.is_some_and(|(found, ..)| found == oid) {
            return Err(incomplete());
        }
        session.execute(format!("DELETE FROM {} WHERE oid = {oid}", input.journal.table())).await?;
        fenced.retain(|(_, fenced)| *fenced != oid);
    }
    for user in &input.drop {
        let Some(account) = session.account(&user.name).await? else {
            continue;
        };
        if account.oid != user.oid || !accepted(Driver::Pgsql, &user.name, &account, rule_for(input, &user.name)) {
            return Err(stale());
        }
        if session.blocked(&[], std::slice::from_ref(user)).await? {
            return Err(in_use());
        }
        session.drop_object(format!("DROP ROLE \"{}\"", user.name)).await?;
    }
    for user in &input.drop {
        if session.account(&user.name).await?.is_some_and(|account| account.oid == user.oid) {
            return Err(incomplete());
        }
    }
    Ok(())
}

fn rule_for<'a>(input: &'a DropInput, name: &str) -> Rule<'a> {
    if name == input.owner {
        Rule::Owner { attempts: &input.attempts, claim: input.claim }
    } else {
        Rule::Extra {
            replication: input.users.iter().any(|user| user.name == name && user.replication),
        }
    }
}

/// Journals the database's original `ALLOW_CONNECTIONS` by OID, once, and closes it to new clients, in one transaction.
fn pg_fence_sql(journal: &Journal, name: &str, oid: i64) -> String {
    let (schema, table) = (&journal.schema, journal.table());
    format!(
        "BEGIN; CREATE SCHEMA IF NOT EXISTS \"{schema}\";
         CREATE TABLE IF NOT EXISTS {table} (oid oid PRIMARY KEY, datname name NOT NULL, allow_connections boolean NOT NULL);
         INSERT INTO {table} SELECT oid, datname, datallowconn FROM pg_catalog.pg_database WHERE oid = {oid}
             ON CONFLICT (oid) DO NOTHING;
         ALTER DATABASE \"{name}\" ALLOW_CONNECTIONS false; COMMIT"
    )
}

/// Gives each fenced database that survives its journaled `ALLOW_CONNECTIONS` back, then clears its journal row.
async fn restore(exact: &Exact<'_>, password: &str, journal: &Journal, fenced: &[(String, i64)]) -> Result<(), Failure> {
    let mut session = Session::admin(exact, Driver::Pgsql, password, None).await?;
    let Session::Pg(connection) = &mut session else {
        return Err(query_failed());
    };
    let exists: bool = sqlx::query_scalar(AssertSqlSafe(format!("SELECT to_regclass({}) IS NOT NULL", journal.regclass())))
        .fetch_one(&mut *connection)
        .await
        .map_err(|_| query_failed())?;
    if !exists {
        session.close().await;
        return Ok(());
    }
    for (name, oid) in fenced {
        let Session::Pg(connection) = &mut session else {
            return Err(query_failed());
        };
        let original: Option<bool> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT j.allow_connections FROM {} j
             JOIN pg_catalog.pg_database d ON d.oid = j.oid WHERE j.oid = $1::bigint::oid AND d.datname = $2::name",
            journal.table()
        )))
        .bind(oid)
        .bind(name)
        .fetch_optional(connection)
        .await
        .map_err(|_| query_failed())?;
        if let Some(original) = original {
            session.execute(format!("ALTER DATABASE \"{name}\" ALLOW_CONNECTIONS {original}")).await?;
        }
        session.execute(format!("DELETE FROM {} WHERE oid = {oid}", journal.table())).await?;
    }
    session.close().await;
    Ok(())
}

/// MySQL: before each drop, the same session repeats the whole classification of that name; only a name still Orbit's
/// goes. Orbit's users that stay lose their grants on the dropped names and the test prefix.
async fn drop_mysql(session: &mut Session, input: &DropInput, prefix: Option<&str>) -> Result<(), Failure> {
    let owner_rule = Rule::Owner { attempts: &input.attempts, claim: input.claim };
    let owner_own = |account: Option<&Account>| {
        classify_account(Driver::Mysql, &input.owner, account, owner_rule) == State::Own
    };
    let names: Vec<String> = input.databases.iter().map(|database| database.name.clone()).collect();
    for name in &names {
        if session.identity().await? != input.server {
            return Err(stale());
        }
        if !session.my_schema(name).await? {
            continue;
        }
        let owner = session.account(&input.owner).await?;
        if !owner_own(owner.as_ref()) || !session.my_held(name, &input.owner, prefix).await? {
            return Err(stale());
        }
        if session.blocked(std::slice::from_ref(name), &[]).await? {
            return Err(in_use());
        }
        session.drop_object(format!("DROP DATABASE `{name}`")).await?;
        if session.my_schema(name).await? {
            return Err(incomplete());
        }
    }
    let grants = keep_grants(&names, prefix);
    for user in &input.keep {
        // Nothing was dropped and no prefix is recorded (a retry after the databases went): no grant to take back.
        let Some(sql) = keep_grants_sql(grants.len()) else {
            break;
        };
        let Session::My(connection) = &mut *session else {
            return Err(query_failed());
        };
        let mut query = sqlx::query_scalar::<_, String>(AssertSqlSafe(sql)).bind(user);
        for grant in &grants {
            query = query.bind(grant);
        }
        let held: Vec<String> = query.fetch_all(connection).await.map_err(|_| query_failed())?;
        for grant in held {
            if !grants.contains(&grant) || grant.contains('`') {
                return Err(stale());
            }
            session.execute(format!("REVOKE ALL PRIVILEGES ON `{grant}`.* FROM '{user}'@'%'")).await?;
        }
    }
    for user in &input.drop {
        if session.identity().await? != input.server {
            return Err(stale());
        }
        let Some(account) = session.account(&user.name).await? else {
            continue;
        };
        if !accepted(Driver::Mysql, &user.name, &account, rule_for(input, &user.name)) {
            return Err(stale());
        }
        if session.blocked(&names, std::slice::from_ref(user)).await? {
            return Err(in_use());
        }
        session.drop_object(format!("DROP USER '{}'@'%'", user.name)).await?;
        if session.account(&user.name).await?.is_some() {
            return Err(incomplete());
        }
    }
    Ok(())
}

/// The MySQL grant names a kept user may hold on what the removal drops: each dropped database and the test prefix.
fn keep_grants(names: &[String], prefix: Option<&str>) -> Vec<String> {
    let mut grants: Vec<String> = names.iter().map(|name| crate::mysql::escape_grant_database(name)).collect();
    if let Some(prefix) = prefix {
        grants.push(format!("{}%", crate::mysql::escape_grant_database(prefix)));
    }
    grants
}

/// The read of a kept user's grants among `count` grant names; none for an empty list, which MySQL cannot take as `IN ()`.
fn keep_grants_sql(count: usize) -> Option<String> {
    (count > 0).then(|| {
        format!(
            "SELECT Db FROM mysql.db WHERE User = ? AND Host = '%' AND Db IN ({})",
            vec!["?"; count].join(",")
        )
    })
}

fn in_use() -> Failure {
    Failure::new("database.in_use", "something still uses a database or user to drop")
}

impl Session {
    /// Runs one DROP. The server's own refusal because something uses the object is `database.in_use`.
    async fn drop_object(&mut self, sql: String) -> Result<(), Failure> {
        let sql = sqlx::raw_sql(AssertSqlSafe(sql));
        match self {
            Self::Pg(connection) => sql.execute(connection).await.map(drop),
            Self::My(connection) => sql.execute(connection).await.map(drop),
        }
        .map_err(|error| if in_use_error(&error) { in_use() } else { query_failed() })
    }
}

/// PostgreSQL `55006` (object in use) or `2BP01` (dependent objects); MySQL 1205 (a lock wait timed out) or 3730 (a
/// foreign key references a table).
fn in_use_error(error: &sqlx::Error) -> bool {
    let Some(database) = error.as_database_error() else {
        return false;
    };
    if let Some(mysql) = database.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return matches!(mysql.number(), 1205 | 3730);
    }
    database.code().is_some_and(|code| matches!(code.as_ref(), "55006" | "2BP01"))
}

fn incomplete() -> Failure {
    Failure::new("database.destroy_incomplete", "a database or user to drop remains")
}

#[cfg(test)]
#[path = "sql_destroy_tests.rs"]
mod tests;
