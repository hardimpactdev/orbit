//! `database.destroy`: removes one database connection's database and logins from the node's PostgreSQL server, and
//! only what Orbit provably made (Orbit's `database_removal_read` and `database_removal_drop`).
//!
//! The read classifies every name before anything changes. The owner login is Orbit's only when it carries the
//! connection's create tag (the attempt the create put on it as the role's comment) and holds no elevated attribute.
//! A recorded extra login is Orbit's when it is plain, with REPLICATION only when its record says so. The database is
//! Orbit's only when that owner holds it. Anything else is foreign and is never dropped: a connection whose create
//! succeeded (`strict`) refuses the removal with `database.ownership_unproven`; one whose create failed keeps the
//! foreign names on the server, and its record goes.
//!
//! The drop is bound to the OIDs the read saw. The database is closed to new sessions first; then, with no new
//! session able to arrive, the blockers are checked again, and only then does anything get dropped. The database goes
//! with everything in it, then the logins. Any failure gives the database its original `ALLOW_CONNECTIONS` back.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::{Context, admin, attempt_tag, lines, name_param, valid_name};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Absent,
    Own,
    Foreign,
}

/// A login as the server holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Role {
    oid: i64,
    /// SUPERUSER, CREATEDB, CREATEROLE or BYPASSRLS.
    elevated: bool,
    replication: bool,
    /// Its comment is the connection's create attempt.
    tagged: bool,
}

/// A database as the server holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Held {
    pub(super) oid: i64,
    owner: i64,
    allow_connections: bool,
}

/// What the Gateway asks to remove.
#[derive(Debug)]
pub(super) struct Plan<'a> {
    pub(super) database: &'a str,
    pub(super) owner: &'a str,
    /// The recorded extra logins and whether each record holds REPLICATION.
    pub(super) users: Vec<(&'a str, bool)>,
    /// The connection's create attempt; a connection with none has no provable owner.
    pub(super) attempt: Option<&'a str>,
    /// The create succeeded: a foreign name refuses the removal instead of staying.
    pub(super) strict: bool,
}

fn reserved(name: &str) -> bool {
    name == "postgres" || name.starts_with("pg_")
}

impl<'a> Plan<'a> {
    fn from_params(params: &'a Value) -> Result<Self, String> {
        let database = name_param(params, "database")?;
        let owner = name_param(params, "owner")?;
        let users = params["users"]
            .as_array()
            .ok_or("params.users must be a list")?
            .iter()
            .map(|u| {
                let name = u["name"]
                    .as_str()
                    .filter(|n| valid_name(n) && !reserved(n) && *n != owner)
                    .ok_or("params.users holds an invalid name")?;
                let replication = u["replication"]
                    .as_bool()
                    .ok_or("params.users holds a user without replication")?;
                Ok((name, replication))
            })
            .collect::<Result<Vec<_>, String>>()?;
        if reserved(owner) {
            return Err("params.owner is a system role".into());
        }
        let attempt = match &params["attempt"] {
            Value::Null => None,
            Value::String(a) if attempt_tag(a) => Some(a.as_str()),
            _ => return Err("params.attempt must be 32 lower-case hex digits".into()),
        };
        let strict = params["strict"]
            .as_bool()
            .ok_or("params.strict must be a boolean")?;
        Ok(Self {
            database,
            owner,
            users,
            attempt,
            strict,
        })
    }

    fn logins(&self) -> impl Iterator<Item = &'a str> + '_ {
        std::iter::once(self.owner).chain(self.users.iter().map(|(u, _)| *u))
    }
}

/// The read of every login and the database the plan names, one line each.
pub(super) fn read_sql(plan: &Plan) -> String {
    let names = plan
        .logins()
        .map(|n| format!("'{n}'"))
        .collect::<Vec<_>>()
        .join(",");
    let tagged = plan.attempt.map_or_else(
        || "false".to_string(),
        |a| format!("coalesce(shobj_description(oid, 'pg_authid') = '{a}', false)"),
    );
    format!(
        "SELECT 'role', rolname, oid, rolsuper OR rolcreatedb OR rolcreaterole OR rolbypassrls, rolreplication, {tagged} \
         FROM pg_catalog.pg_authid WHERE rolname IN ({names});\n\
         SELECT 'database', datname, oid, datdba, datallowconn FROM pg_catalog.pg_database WHERE datname = '{}';\n",
        plan.database
    )
}

/// What the server holds under the plan's names.
#[derive(Debug, Default)]
pub(super) struct Found {
    roles: HashMap<String, Role>,
    database: Option<Held>,
}

fn parse_found(out: &str) -> Result<Found, String> {
    let unexpected = || format!("the server answered {:?}", out.trim());
    let flag = |v: &str| match v {
        "t" => Ok(true),
        "f" => Ok(false),
        _ => Err(unexpected()),
    };
    let number = |v: &str| v.parse::<i64>().map_err(|_| unexpected());
    let mut found = Found::default();
    for line in lines(out) {
        match line.split('|').collect::<Vec<_>>()[..] {
            ["role", name, oid, elevated, replication, tagged] => {
                found.roles.insert(
                    name.to_owned(),
                    Role {
                        oid: number(oid)?,
                        elevated: flag(elevated)?,
                        replication: flag(replication)?,
                        tagged: flag(tagged)?,
                    },
                );
            }
            ["database", _, oid, owner, allow] => {
                found.database = Some(Held {
                    oid: number(oid)?,
                    owner: number(owner)?,
                    allow_connections: flag(allow)?,
                });
            }
            _ => return Err(unexpected()),
        }
    }
    Ok(found)
}

/// Every name of the plan, classified.
#[derive(Debug)]
pub(super) struct Classified<'a> {
    owner: (State, Option<i64>),
    users: Vec<(&'a str, State, Option<i64>)>,
    database: (State, Option<Held>),
}

fn classify<'a>(plan: &Plan<'a>, found: &Found) -> Classified<'a> {
    let state = |role: Option<&Role>, own: &dyn Fn(&Role) -> bool| match role {
        None => State::Absent,
        Some(r) if !r.elevated && own(r) => State::Own,
        Some(_) => State::Foreign,
    };
    let owner_role = found.roles.get(plan.owner);
    let owner = state(owner_role, &|r| r.tagged && !r.replication);
    let users = plan
        .users
        .iter()
        .map(|(name, replication)| {
            let role = found.roles.get(*name);
            let s = state(role, &|r| *replication || !r.replication);
            (*name, s, role.map(|r| r.oid))
        })
        .collect();
    let database = match found.database {
        None => (State::Absent, None),
        Some(held) => {
            let own = owner == State::Own && owner_role.map(|r| r.oid) == Some(held.owner);
            (if own { State::Own } else { State::Foreign }, Some(held))
        }
    };
    Classified {
        owner: (owner, owner_role.map(|r| r.oid)),
        users,
        database,
    }
}

impl<'a> Classified<'a> {
    fn foreign(&self, plan: &Plan<'a>) -> Vec<&'a str> {
        let mut names = Vec::new();
        if self.owner.0 == State::Foreign {
            names.push(plan.owner);
        }
        names.extend(
            self.users
                .iter()
                .filter(|(_, s, _)| *s == State::Foreign)
                .map(|(n, ..)| *n),
        );
        if self.database.0 == State::Foreign {
            names.push(plan.database);
        }
        names
    }

    fn own_database(&self) -> Option<Held> {
        (self.database.0 == State::Own)
            .then_some(self.database.1)
            .flatten()
    }

    /// The logins to drop, extra users first, each bound to its OID.
    fn own_roles(&self, plan: &Plan<'a>) -> Vec<(&'a str, i64)> {
        let mut roles: Vec<_> = self
            .users
            .iter()
            .filter_map(|(n, s, oid)| (*s == State::Own).then_some((*n, (*oid)?)))
            .collect();
        if let (State::Own, Some(oid)) = self.owner {
            roles.push((plan.owner, oid));
        }
        roles
    }
}

/// Counts what still uses the database or the logins to drop: sessions, replication slots, prepared transactions and
/// subscriptions on the database; the logins' dependencies outside it.
pub(super) fn blockers_sql(database: Option<(&str, i64)>, roles: &[(&str, i64)]) -> String {
    let mut parts = Vec::new();
    if let Some((name, oid)) = database {
        parts.push(format!(
            "SELECT 1 FROM pg_catalog.pg_stat_activity WHERE datid = {oid} AND pid <> pg_backend_pid() \
             UNION ALL SELECT 1 FROM pg_catalog.pg_replication_slots WHERE datoid = {oid} \
             UNION ALL SELECT 1 FROM pg_catalog.pg_prepared_xacts WHERE database = '{name}' \
             UNION ALL SELECT 1 FROM pg_catalog.pg_subscription WHERE subdbid = {oid}"
        ));
    }
    if !roles.is_empty() {
        let oids = roles
            .iter()
            .map(|(_, oid)| oid.to_string())
            .collect::<Vec<_>>()
            .join(",");
        // What the logins own or are granted inside the database goes with it, and so does the database itself.
        let inside = database.map_or_else(String::new, |(_, oid)| {
            format!(
                " AND dep.dbid <> {oid} \
                 AND NOT (dep.dbid = 0 AND dep.classid = 'pg_catalog.pg_database'::regclass AND dep.objid = {oid})"
            )
        });
        parts.push(format!(
            "SELECT 1 FROM pg_catalog.pg_shdepend dep WHERE dep.refclassid = 'pg_catalog.pg_authid'::regclass \
             AND dep.refobjid = ANY (ARRAY[{oids}]::oid[]){inside}"
        ));
    }
    if parts.is_empty() {
        return "SELECT 0".into();
    }
    format!(
        "SELECT count(*) FROM ({}) blockers",
        parts.join(" UNION ALL ")
    )
}

/// The drop, bound to the OIDs the read saw. Nothing is dropped before the database is closed to new sessions and the
/// blockers are counted again.
pub(super) fn drop_sql(database: Option<(&str, Held)>, roles: &[(&str, i64)]) -> String {
    let mut sql = String::new();
    if let Some((name, held)) = database {
        let Held { oid, owner, .. } = held;
        sql.push_str(&format!(
            "DO $orbit$ BEGIN IF NOT EXISTS (SELECT FROM pg_catalog.pg_database WHERE oid = {oid} AND datname = '{name}' \
             AND datdba = {owner}) THEN RAISE EXCEPTION 'database.stale'; END IF; END $orbit$;\n\
             ALTER DATABASE \"{name}\" ALLOW_CONNECTIONS false;\n\
             DO $orbit$ BEGIN IF ({}) > 0 THEN RAISE EXCEPTION 'database.in_use'; END IF; END $orbit$;\n\
             DROP DATABASE \"{name}\";\n",
            blockers_sql(Some((name, oid)), roles)
        ));
    }
    for (name, oid) in roles {
        sql.push_str(&format!(
            "DO $orbit$ BEGIN IF EXISTS (SELECT FROM pg_catalog.pg_authid WHERE rolname = '{name}' AND oid <> {oid}) \
             THEN RAISE EXCEPTION 'database.stale'; END IF; END $orbit$;\n\
             DROP ROLE IF EXISTS \"{name}\";\n"
        ));
    }
    sql
}

/// Gives a database that is still there its original `ALLOW_CONNECTIONS` back.
fn restore_sql(name: &str, held: Held) -> String {
    format!(
        "DO $orbit$ BEGIN IF EXISTS (SELECT FROM pg_catalog.pg_database WHERE oid = {}) THEN \
         ALTER DATABASE \"{name}\" ALLOW_CONNECTIONS {}; END IF; END $orbit$;\n",
        held.oid, held.allow_connections
    )
}

fn in_use(database: &str) -> String {
    format!(
        "database.in_use: sessions, replication, subscriptions or other databases still use {database} or its logins"
    )
}

/// What a failed drop means: the server's refusal because something uses the object is `database.in_use`.
fn drop_failure(database: &str, error: String) -> String {
    if error.contains("database.in_use")
        || error.contains("being accessed by other users")
        || error.contains("used by logical replication subscription")
        || error.contains("depend on it")
    {
        in_use(database)
    } else if error.contains("database.stale") {
        format!("database.stale: a name changed on the server while {database} was removed")
    } else {
        error
    }
}

/// What a removal drops, each name bound to the OID the read saw, and the foreign names that stay.
#[derive(Debug)]
pub(super) struct Removal<'a> {
    name: &'a str,
    database: Option<Held>,
    roles: Vec<(&'a str, i64)>,
    kept: Vec<&'a str>,
}

/// Reads and classifies every name of the plan. A strict plan with a foreign name is `database.ownership_unproven`.
pub(super) fn prepare<'a>(ctx: &Context, plan: &Plan<'a>) -> Result<Removal<'a>, String> {
    let found = parse_found(&admin(ctx, &read_sql(plan))?)?;
    let classified = classify(plan, &found);
    let kept = classified.foreign(plan);
    if plan.strict && !kept.is_empty() {
        return Err(format!(
            "database.ownership_unproven: Orbit cannot prove it made {} on the server",
            kept.join(", ")
        ));
    }
    Ok(Removal {
        name: plan.database,
        database: classified.own_database(),
        roles: classified.own_roles(plan),
        kept,
    })
}

impl Removal<'_> {
    fn bound_database(&self) -> Option<(&str, Held)> {
        self.database.map(|held| (self.name, held))
    }

    /// Refuses while anything uses what would go; nothing has changed yet.
    pub(super) fn check(&self, ctx: &Context) -> Result<(), String> {
        let sql = blockers_sql(self.bound_database().map(|(n, h)| (n, h.oid)), &self.roles);
        if lines(&admin(ctx, &format!("{sql};\n"))?) != ["0"] {
            return Err(in_use(self.name));
        }
        Ok(())
    }

    /// Runs the drop; on failure, restores the database's `ALLOW_CONNECTIONS`. Then proves each name is gone.
    pub(super) fn run(&self, ctx: &Context) -> Result<(), String> {
        let database = self.bound_database();
        if let Err(error) = admin(ctx, &drop_sql(database, &self.roles)) {
            let error = drop_failure(self.name, error);
            if let Some((db, held)) = database {
                admin(ctx, &restore_sql(db, held)).map_err(|e| {
                    format!("{error}; restoring ALLOW_CONNECTIONS on {db} failed too: {e}")
                })?;
            }
            return Err(error);
        }
        let oids: Vec<String> = self.roles.iter().map(|(_, oid)| oid.to_string()).collect();
        let left = admin(
            ctx,
            &format!(
                "SELECT (SELECT count(*) FROM pg_catalog.pg_database WHERE oid = {}) \
                 + (SELECT count(*) FROM pg_catalog.pg_authid WHERE oid = ANY (ARRAY[{}]::oid[]));\n",
                self.database.map_or(0, |h| h.oid),
                oids.join(",")
            ),
        )?;
        if lines(&left) != ["0"] {
            return Err(format!(
                "database.destroy_incomplete: {} or its logins are still there",
                self.name
            ));
        }
        Ok(())
    }
}

/// Classifies, then refuses or drops (see the module docs). Answers what went and the foreign names that stayed.
pub fn destroy(ctx: &Context, params: &Value) -> Result<Value, String> {
    let plan = Plan::from_params(params)?;
    let removal = prepare(ctx, &plan)?;
    removal.check(ctx)?;
    removal.run(ctx)?;
    Ok(json!({
        "database": plan.database,
        "dropped": removal.database.is_some(),
        "users": removal.roles.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        "kept": removal.kept,
    }))
}

#[cfg(test)]
#[path = "destroy_tests.rs"]
mod tests;
