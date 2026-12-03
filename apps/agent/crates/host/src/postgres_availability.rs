//! Database availability and journal maintenance in one exact PostgreSQL run.

use std::{collections::BTreeSet, path::Path};

use orbit_executor_core::order::VerifiedOrder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_postgres::GenericClient;

use crate::database_run::{self, Login, Run, Target};
use crate::postgres_managed::{query_failed, validate_names, within};
use crate::postgres_removal::admin;
use crate::{Failure, invalid};

const MAX_DATABASES: usize = 128;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    run: Target,
    databases: Vec<String>,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clear {
    run: Target,
    databases: Vec<String>,
    journal: Journal,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    schema: String,
    table: String,
}

impl Journal {
    fn relation(&self) -> Result<String, Failure> {
        validate_names(&[&self.schema, &self.table])?;
        let normalized = self.schema.to_ascii_lowercase();
        if normalized.starts_with("pg_") || normalized == "information_schema" {
            return Err(invalid("protected PostgreSQL schema"));
        }
        Ok(format!(r#""{}"."{}""#, self.schema, self.table))
    }
}

fn validate(run: &Target, databases: &[String]) -> Result<(), Failure> {
    if run.user != "postgres" || databases.is_empty() || databases.len() > MAX_DATABASES {
        return Err(invalid("invalid PostgreSQL availability target"));
    }

    let mut distinct = BTreeSet::new();
    for database in databases {
        if database.is_empty()
            || database.len() > 64
            || !database
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || !distinct.insert(database)
        {
            return Err(invalid("invalid PostgreSQL database name list"));
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct Database {
    name: String,
    oid: Option<u32>,
    allow_connections: Option<bool>,
}

async fn availability(client: &impl GenericClient, names: &[String]) -> Result<Vec<Database>, Failure> {
    let rows = client
        .query(
            "SELECT requested.name, d.oid, d.datallowconn
             FROM unnest($1::text[]) WITH ORDINALITY AS requested(name, position)
             LEFT JOIN pg_catalog.pg_database d ON d.datname::text = requested.name
             ORDER BY requested.position",
            &[&names],
        )
        .await
        .map_err(|_| query_failed())?;
    rows.into_iter()
        .map(|row| {
            Ok(Database {
                name: row.try_get(0).map_err(|_| query_failed())?,
                oid: row.try_get(1).map_err(|_| query_failed())?,
                allow_connections: row.try_get(2).map_err(|_| query_failed())?,
            })
        })
        .collect()
}

fn require_available(databases: &[Database]) -> Result<(), Failure> {
    type Refusal = (fn(&Database) -> bool, &'static str, &'static str);
    let refusals: [Refusal; 2] = [
        (
            |database: &Database| database.oid.is_none(),
            "postgres.database_missing",
            "PostgreSQL databases are missing",
        ),
        (
            |database: &Database| database.allow_connections == Some(false),
            "postgres.database_closed",
            "PostgreSQL databases refuse connections",
        ),
    ];
    for (matches, code, message) in refusals {
        let mut refused: Vec<_> = databases
            .iter()
            .filter(|database| matches(database))
            .map(|database| database.name.as_str())
            .collect();
        if !refused.is_empty() {
            refused.sort_unstable();
            return Err(Failure::new(
                code,
                format!("{message}: {}", refused.join(", ")),
            ));
        }
    }
    Ok(())
}

/// Reads the OID and availability of each admitted database on the exact container run.
///
/// # Errors
///
/// The order, connection, or catalog result could not be verified.
pub fn postgres_database_availability_read(
    order: &VerifiedOrder,
    key: &Path,
) -> Result<Value, Failure> {
    let input: Read = database_run::input(order)?;
    validate(&input.run, &input.databases)?;
    let credential: Login = database_run::secret(order, key)?;
    let run = Run::attach(&input.run)?;
    within(run.deadline, async {
        let client = admin(&run, &credential.password).await?;
        let databases = availability(&client, &input.databases).await?;
        run.check()?;
        Ok(json!({"databases": databases}))
    })
}

/// Checks database availability and clears matching OID/name pairs in the supplied journal.
///
/// # Errors
///
/// The exact run or availability could not be verified, or the transaction failed.
pub fn postgres_database_journal_clear(
    order: &VerifiedOrder,
    key: &Path,
) -> Result<Value, Failure> {
    let input: Clear = database_run::input(order)?;
    let relation = input.journal.relation()?;
    validate(&input.run, &input.databases)?;
    let credential: Login = database_run::secret(order, key)?;
    let run = Run::attach(&input.run)?;
    within(run.deadline, async {
        let mut client = admin(&run, &credential.password).await?;
        let transaction = client.transaction().await.map_err(|_| query_failed())?;
        // Keep the database identity and connection policy fixed until the journal change commits.
        transaction
            .batch_execute("LOCK TABLE pg_catalog.pg_database IN SHARE MODE")
            .await
            .map_err(|_| query_failed())?;
        require_available(&availability(&transaction, &input.databases).await?)?;
        let journal_exists: bool = transaction
            .query_one(
                "SELECT pg_catalog.to_regclass($1) IS NOT NULL",
                &[&relation],
            )
            .await
            .map_err(|_| query_failed())?
            .try_get(0)
            .map_err(|_| query_failed())?;
        let cleared = if journal_exists {
            transaction
                .execute(
                    &format!("DELETE FROM {relation} j USING pg_catalog.pg_database d
                              WHERE d.oid = j.oid AND d.datname = j.datname AND d.datname::text = ANY($1)"),
                    &[&input.databases],
                )
                .await
                .map_err(|_| query_failed())?
        } else {
            0
        };
        run.check()?;
        transaction.commit().await.map_err(|_| query_failed())?;
        Ok(json!({"committed": true, "cleared": cleared}))
    })
}

#[cfg(test)]
mod tests {
    use super::{Database, Journal, Target, require_available, validate};

    #[test]
    fn preflight_preserves_case_and_rejects_repeated_or_malformed_names() {
        let run = Target {
            id: "0".repeat(64),
            started_at: "fixture".into(),
            port: 5432,
            user: "postgres".into(),
        };
        assert!(validate(&run, &["App_1".into(), "app_1".into()]).is_ok());
        assert!(validate(&run, &["app".into(), "app".into()]).is_err());
        assert!(validate(&run, &["app';".into()]).is_err());
        assert!(validate(&run, &[]).is_err());
    }

    #[test]
    fn journal_refuses_missing_before_closed_and_accepts_available_databases() {
        let closed = Database {
            name: "closed".into(),
            oid: Some(12_345),
            allow_connections: Some(false),
        };
        let missing = Database {
            name: "missing".into(),
            oid: None,
            allow_connections: None,
        };
        assert_eq!(
            require_available(&[closed, missing]).unwrap_err().code,
            "postgres.database_missing"
        );
        let mut available = Database {
            name: "existing".into(),
            oid: Some(12_346),
            allow_connections: Some(false),
        };
        assert_eq!(
            require_available(std::slice::from_ref(&available))
                .unwrap_err()
                .code,
            "postgres.database_closed"
        );
        available.allow_connections = Some(true);
        assert!(require_available(&[available]).is_ok());
    }

    #[test]
    fn journal_relation_quotes_identifiers_and_rejects_system_schemas() {
        let mut journal = Journal {
            schema: "custom_admin".into(),
            table: "List".into(),
        };
        assert_eq!(journal.relation().unwrap(), r#""custom_admin"."List""#);
        journal.schema = "pg_catalog".into();
        assert!(journal.relation().is_err());
        journal.schema = "custom_admin".into();
        journal.table = "a\";\"b".into();
        assert!(journal.relation().is_err());
    }
}
