//! Guarded PostgreSQL creation and credential assignment.
use std::{cell::Cell, future::Future, path::Path};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use orbit_executor_core::order::VerifiedOrder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::{error::SqlState, Client};
use zeroize::Zeroize as _;

use crate::database_run::{self, Login, Run, Target};
use crate::postgres_managed::{query_failed, validate_names, within, within_or};
use crate::postgres_removal::{admin, cluster, validate_role};
use crate::{invalid, Failure};

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cluster {
    system_id: String,
    epoch: i64,
}

impl Cluster {
    pub(crate) async fn check(&self, client: &Client) -> Result<(), Failure> {
        let (system_id, epoch) = cluster(client).await?;
        if self.system_id == system_id && self.epoch == epoch {
            Ok(())
        } else {
            Err(stale())
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    run: Target,
    cluster: Cluster,
    role: String,
    attempt: Option<String>,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assign {
    run: Target,
    cluster: Cluster,
    role: String,
    role_oid: u32,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateDatabase {
    run: Target,
    cluster: Cluster,
    role: String,
    role_oid: u32,
    database: String,
    attempt: Option<String>,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadDatabase {
    run: Target,
    cluster: Cluster,
    database: String,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assignment {
    password: String,
    verifier: String,
}

impl Drop for Assignment {
    fn drop(&mut self) {
        self.password.zeroize();
        self.verifier.zeroize();
    }
}

pub(crate) fn stale() -> Failure {
    Failure::new(
        "postgres.identity_mismatch",
        "the PostgreSQL resource identity did not match",
    )
}

pub(crate) async fn lock_roles(client: &Client) -> Result<(), Failure> {
    client
        .batch_execute("BEGIN; LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE")
        .await
        .map_err(|_| query_failed())
}

pub(crate) async fn check_role(client: &Client, role: &str, oid: u32) -> Result<(), Failure> {
    if crate::postgres_removal::owner_oid(client, role).await? == Some(oid) {
        Ok(())
    } else {
        Err(stale())
    }
}

pub(crate) async fn commit(client: &Client, run: &Run<'_>) -> Result<(), Failure> {
    run.check()?;
    client
        .batch_execute("COMMIT")
        .await
        .map_err(|_| unknown())?;
    run.check().map_err(|_| unknown())
}

/// A timeout after a write was submitted cannot establish the transaction outcome.
pub(crate) fn within_write<T>(
    run: &Run<'_>,
    submitted: &Cell<bool>,
    work: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    within_or(run.deadline, work, || if submitted.get() { unknown() } else { query_failed() })
}

fn unknown() -> Failure {
    Failure::new(
        "postgres.write_outcome_unknown",
        "the PostgreSQL transaction outcome could not be verified",
    )
}

pub(crate) fn attempt_tag(attempt: Option<&str>) -> Result<Option<&str>, Failure> {
    if attempt.is_some_and(|tag| tag.len() != 32 || !tag.bytes().all(|byte|
        byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))) {
        return Err(invalid("invalid PostgreSQL creation attempt"));
    }
    Ok(attempt)
}

pub(crate) async fn tagged_role(client: &Client, role: &str, attempt: &str) -> Result<Option<u32>, Failure> {
    client.query_opt(
        "SELECT oid FROM pg_roles WHERE rolname=$1 AND shobj_description(oid, 'pg_authid')=$2",
        &[&role, &attempt],
    ).await.map_err(|_| query_failed())?
        .map(|row| row.try_get(0).map_err(|_| query_failed())).transpose()
}

/// Reads the OID of a named database in the pinned cluster, if present.
///
/// # Errors
///
/// The cluster, database query or container run could not be verified.
pub fn postgres_database_read(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: ReadDatabase = database_run::input(order)?;
    validate_names(&[&input.database])?;
    if input.run.user != "postgres" {
        return Err(invalid("invalid administrative PostgreSQL login"));
    }
    let login: Login = database_run::secret(order, key)?;
    let run = Run::attach(&input.run)?;
    within(run.deadline, async {
        let client = admin(&run, &login.password).await?;
        input.cluster.check(&client).await?;
        let oid = client.query_opt(
            "SELECT oid FROM pg_database WHERE datname=$1",
            &[&input.database],
        ).await.map_err(|_| query_failed())?.map(|row| row.try_get::<_,u32>(0))
            .transpose().map_err(|_| query_failed())?;
        run.check()?;
        Ok(json!({"cluster":input.cluster,"database_oid":oid}))
    })
}

/// Creates a fresh database and reads back its OID on the exact container run.
///
/// # Errors
///
/// The cluster, role, name absence or database creation could not be verified.
pub fn postgres_database_create(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: CreateDatabase = database_run::input(order)?;
    validate_role(&input.run, &input.role)?;
    validate_names(&[&input.database])?;
    let attempt = attempt_tag(input.attempt.as_deref())?;
    let name = input.database.to_ascii_lowercase();
    if matches!(
        name.as_str(),
        "postgres" | "mysql" | "sys" | "information_schema" | "performance_schema"
    ) || name.starts_with("template")
    {
        return Err(invalid("protected PostgreSQL database"));
    }
    let login: Login = database_run::secret(order, key)?;
    let run = Run::attach(&input.run)?;
    let submitted = Cell::new(false);
    within_write(&run, &submitted, async {
        let client = admin(&run, &login.password).await?;
        input.cluster.check(&client).await?;
        check_role(&client, &input.role, input.role_oid).await?;
        if let Some(attempt) = attempt {
            if tagged_role(&client, &input.role, attempt).await? != Some(input.role_oid) {
                return Err(stale());
            }
            if let Some(oid) = crate::postgres_removal::database_oid(&client, &input.database, input.role_oid).await? {
                run.check()?;
                return Ok(json!({"cluster": input.cluster, "database_oid": oid, "role_oid": input.role_oid}));
            }
        }
        run.check()?;
        submitted.set(true);
        client
            .batch_execute(&format!(
                "CREATE DATABASE \"{}\" OWNER \"{}\"",
                input.database, input.role
            ))
            .await
            .map_err(|error| {
                if error.code() == Some(&SqlState::DUPLICATE_DATABASE) {
                    Failure::new("postgres.name_conflict", "the PostgreSQL database already exists")
                } else {
                    unknown()
                }
            })?;
        let oid = crate::postgres_removal::database_oid(&client, &input.database, input.role_oid)
            .await
            .map_err(|_| unknown())?
            .ok_or_else(unknown)?;
        run.check().map_err(|_| unknown())?;
        Ok(json!({"cluster": input.cluster, "database_oid": oid, "role_oid": input.role_oid}))
    })
}

/// Creates a fresh, unprivileged login and returns the role OID issued by this transaction.
///
/// # Errors
///
/// The signed input, run, cluster, name absence or commit could not be established.
pub fn postgres_role_create(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: Create = database_run::input(order)?;
    validate_role(&input.run, &input.role)?;
    let attempt = attempt_tag(input.attempt.as_deref())?;
    let login: Login = database_run::secret(order, key)?;
    let run = Run::attach(&input.run)?;
    let submitted = Cell::new(false);
    within_write(&run, &submitted, async {
        let client = admin(&run, &login.password).await?;
        input.cluster.check(&client).await?;
        lock_roles(&client).await?;
        if let Some(attempt) = attempt {
            if let Some(oid) = tagged_role(&client, &input.role, attempt).await? {
                check_role(&client, &input.role, oid).await?;
                run.check()?;
                return Ok(json!({"cluster": input.cluster, "role_oid": oid}));
            }
        }
        if client
            .query_opt(
                "SELECT oid FROM pg_catalog.pg_roles WHERE rolname=$1",
                &[&input.role],
            )
            .await
            .map_err(|_| query_failed())?
            .is_some()
        {
            return Err(Failure::new(
                "postgres.name_conflict",
                "the PostgreSQL role already exists",
            ));
        }
        client.batch_execute(&format!(
            "CREATE ROLE \"{}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS",
            input.role,
        )).await.map_err(|_| query_failed())?;
        if let Some(attempt) = attempt {
            client.batch_execute(&format!("COMMENT ON ROLE \"{}\" IS '{attempt}'", input.role))
                .await.map_err(|_| query_failed())?;
        }
        let oid = crate::postgres_removal::owner_oid(&client, &input.role)
            .await?
            .ok_or_else(stale)?;
        submitted.set(true);
        commit(&client, &run).await?;
        Ok(json!({"cluster": input.cluster, "role_oid": oid}))
    })
}

pub(crate) fn verifier_ok(verifier: &str) -> bool {
    let Some((salt, keys)) = verifier
        .strip_prefix("SCRAM-SHA-256$4096:")
        .and_then(|v| v.split_once('$'))
    else {
        return false;
    };
    let Some((stored, server)) = keys.split_once(':') else {
        return false;
    };
    [(salt, 16), (stored, 32), (server, 32)]
        .iter()
        .all(|(value, len)| {
            STANDARD
                .decode(value)
                .is_ok_and(|bytes| bytes.len() == *len)
        })
}

/// Installs one sealed SCRAM verifier on the identified unprivileged role.
///
/// # Errors
///
/// The credential, role, cluster, logging scope or commit could not be verified.
pub fn postgres_role_credential_ensure(
    order: &VerifiedOrder,
    key: &Path,
) -> Result<Value, Failure> {
    let input: Assign = database_run::input(order)?;
    validate_role(&input.run, &input.role)?;
    let credential: Assignment = database_run::secret(order, key)?;
    if !verifier_ok(&credential.verifier) {
        return Err(invalid("invalid sealed PostgreSQL verifier"));
    }
    let run = Run::attach(&input.run)?;
    let submitted = Cell::new(false);
    within_write(&run, &submitted, async {
        let client = admin(&run, &credential.password).await?;
        input.cluster.check(&client).await?;
        lock_roles(&client).await?;
        check_role(&client, &input.role, input.role_oid).await?;
        let plain_logging: bool = client
            .query_one(
                "SELECT current_setting('shared_preload_libraries') = ''
                AND current_setting('session_preload_libraries') = ''
                AND current_setting('local_preload_libraries') = ''",
                &[],
            )
            .await
            .map_err(|_| query_failed())?
            .get(0);
        if !plain_logging {
            return Err(Failure::new(
                "postgres.logging_unsupported",
                "the PostgreSQL logging settings are outside the supported scope",
            ));
        }
        client
            .batch_execute(
                "SET LOCAL log_statement = 'none';
             SET LOCAL log_min_duration_statement = -1;
             SET LOCAL log_min_duration_sample = -1;
             SET LOCAL log_transaction_sample_rate = 0;
             SET LOCAL log_parameter_max_length = 0;
             SET LOCAL log_parameter_max_length_on_error = 0;
             SET LOCAL log_min_error_statement = 'panic';
             SET LOCAL log_min_messages = 'panic';
             SET LOCAL log_duration = off",
            )
            .await
            .map_err(|_| query_failed())?;
        let state: i32 = client
            .query_one(
                "SELECT CASE WHEN rolpassword IS NULL THEN 0 WHEN rolpassword=$2 THEN 1 ELSE 2 END
             FROM pg_catalog.pg_authid WHERE oid=$1",
                &[&input.role_oid, &credential.verifier],
            )
            .await
            .map_err(|_| query_failed())?
            .get(0);
        if state == 2 {
            return Err(stale());
        }
        if state == 0 {
            client
                .execute(
                    "SELECT set_config('creation.verifier', $1, true)",
                    &[&credential.verifier],
                )
                .await
                .map_err(|_| query_failed())?;
            client
                .batch_execute(&format!(
                    "DO $$ BEGIN EXECUTE format('ALTER ROLE %I PASSWORD %L', '{}',
                    current_setting('creation.verifier')); END $$",
                    input.role,
                ))
                .await
                .map_err(|_| query_failed())?;
            let matches: bool = client
                .query_one(
                    "SELECT coalesce(rolpassword=$2,false) FROM pg_catalog.pg_authid WHERE oid=$1",
                    &[&input.role_oid, &credential.verifier],
                )
                .await
                .map_err(|_| query_failed())?
                .get(0);
            if !matches {
                return Err(stale());
            }
        }
        submitted.set(true);
        commit(&client, &run).await?;
        Ok(json!({"cluster": input.cluster, "role_oid": input.role_oid, "assigned": true}))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifier_accepts_only_the_expected_scram_encoding() {
        let salt = STANDARD.encode([1; 16]);
        let key = STANDARD.encode([2; 32]);
        let valid = format!("SCRAM-SHA-256$4096:{salt}${key}:{key}");
        assert!(verifier_ok(&valid));
        assert!(!verifier_ok(&valid.replace("4096", "4097")));
        assert!(!verifier_ok(&format!("{valid}'")));
        assert!(!verifier_ok("plain password"));
    }
}
