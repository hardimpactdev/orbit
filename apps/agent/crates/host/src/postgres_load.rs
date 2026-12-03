//! Loads a bounded plain `pg_dump` into one empty, OID-bound PostgreSQL database.

use std::{fs::File, io::Read as _, os::unix::fs::MetadataExt as _, path::Path};

use orbit_executor_core::order::VerifiedOrder;
use rustix::{
    fs::{openat2, Mode, OFlags, ResolveFlags, CWD},
    thread::{set_thread_gid, set_thread_groups, set_thread_uid},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::{types::ToSql, Client};

use crate::{
    database_run::{self, Run, Target},
    postgres_managed::{check_login, login_service, query_failed, validate_names, within},
    postgres_plain::{self, Table},
    postgres_removal::{admin, cluster, database_oid, owner_oid, Identity},
    Failure, NodeSystem,
};

const MAX_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    run: Target,
    database: String,
    owner: String,
    identity: Identity,
    path: String,
    file_account: String,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    password: String,
    owner_password: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Commit {
    xid: String,
    tables: u16,
    bytes_read: u64,
}

fn file_refused() -> Failure {
    Failure::new(
        "postgres.dump_file_refused",
        "the plain dump file could not be opened safely",
    )
}

fn mismatch() -> Failure {
    Failure::new(
        "postgres.identity_mismatch",
        "the PostgreSQL resource identity did not match",
    )
}

fn unknown() -> Failure {
    Failure::new(
        "postgres.load_outcome_unknown",
        "the PostgreSQL load outcome could not be verified",
    )
}

fn read_file(input: &Input) -> Result<String, Failure> {
    let path = &input.path;
    if path.len() > 1024
        || !path.as_bytes().ends_with(b".sql")
        || !path.strip_prefix('/').is_some_and(|relative| {
            relative.split('/').all(|segment| {
                !matches!(segment, "" | "." | "..")
                    && segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            })
        })
        || input.file_account.is_empty()
        || !input
            .file_account
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    {
        return Err(file_refused());
    }
    let account = crate::account::passwd_entry(&NodeSystem::new(""), &input.file_account)
        .map_err(|_| file_refused())?
        .filter(|entry| entry.user == input.file_account && entry.uid != 0 && entry.gid != 0)
        .ok_or_else(file_refused)?;
    // Linux credential changes apply only to this disposable thread. Open and read as the
    // named account, with no inherited privileged supplementary groups.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, || {
                set_thread_groups(&[]).map_err(|_| file_refused())?;
                set_thread_gid(rustix::process::Gid::from_raw(account.gid))
                    .map_err(|_| file_refused())?;
                set_thread_uid(rustix::process::Uid::from_raw(account.uid))
                    .map_err(|_| file_refused())?;
                let file = File::from(
                    openat2(
                        CWD,
                        path.as_str(),
                        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                        ResolveFlags::NO_SYMLINKS,
                    )
                    .map_err(|_| file_refused())?,
                );
                let meta = file.metadata().map_err(|_| file_refused())?;
                if !meta.is_file()
                    || meta.uid() != account.uid
                    || meta.mode() & 0o400 == 0
                    || meta.len() == 0
                    || meta.len() > MAX_BYTES
                {
                    return Err(file_refused());
                }
                let mut dump = String::new();
                file.take(MAX_BYTES + 1)
                    .read_to_string(&mut dump)
                    .map_err(|_| file_refused())?;
                if usize::try_from(meta.len()).ok() != Some(dump.len()) {
                    return Err(file_refused());
                }
                Ok(dump)
            })
            .map_err(|_| file_refused())?
            .join()
            .map_err(|_| file_refused())?
    })
}

async fn checked(client: &Client, input: &Input) -> Result<(), Failure> {
    if cluster(client).await? != (input.identity.system_id.clone(), input.identity.epoch)
        || owner_oid(client, &input.owner).await? != Some(input.identity.role_oid)
        || database_oid(client, &input.database, input.identity.role_oid).await?
            != Some(input.identity.database_oid)
    {
        return Err(mismatch());
    }
    Ok(())
}

async fn count(client: &Client) -> Result<i64, Failure> {
    client.query_one(
        "SELECT count(*) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON c.relnamespace=n.oid
         WHERE c.relkind IN ('r','p','v','m','f') AND n.nspname <> 'information_schema'
         AND n.nspname !~ '^pg_'",
        &[],
    ).await.map_err(|_| query_failed())?.try_get(0).map_err(|_| query_failed())
}

async fn table(client: &Client, name: &str, table: Table<'_>) -> Result<(), Failure> {
    use std::fmt::Write as _;

    let relation = format!("public.\"{name}\"");
    let mut definition = Vec::new();
    let mut values = String::new();
    for (index, (column, data_type)) in table.columns.iter().enumerate() {
        definition.push(format!("\"{column}\" pg_catalog.{data_type}"));
        let comma = if index == 0 { "" } else { ", " };
        write!(values, "{comma}x{index}::pg_catalog.{data_type}").map_err(|_| query_failed())?;
    }
    let columns = definition.join(", ");
    client
        .batch_execute(&format!(
            "CREATE TABLE {relation} ({columns}) USING heap TABLESPACE pg_default"
        ))
        .await
        .map_err(|_| query_failed())?;
    let placeholders = (1..=table.columns.len())
        .map(|index| format!("${index}::pg_catalog.text[]"))
        .collect::<Vec<_>>()
        .join(", ");
    let aliases = (0..table.columns.len())
        .map(|index| format!("x{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let args = table
        .values
        .iter()
        .map(|column| -> &(dyn ToSql + Sync) { column })
        .collect::<Vec<_>>();
    client.execute(
        &format!("INSERT INTO {relation} SELECT {values} FROM UNNEST({placeholders}) AS input({aliases})"),
        &args,
    ).await.map_err(|_| query_failed())?;
    Ok(())
}

fn proof(commit: &Commit) -> Value {
    json!({"exit_code": 0, "bytes_read": commit.bytes_read, "tables": commit.tables})
}

async fn recover(
    run: &Run<'_>,
    input: &Input,
    password: &str,
    record: &Value,
) -> Result<Value, Failure> {
    let commit: Commit = serde_json::from_value(record.clone()).map_err(|_| unknown())?;
    if commit.xid.parse::<u64>().map_or(true, |xid| xid < 3)
        || !(1..=128).contains(&commit.tables)
        || !(1..=MAX_BYTES).contains(&commit.bytes_read)
    {
        return Err(unknown());
    }
    let client = admin(run, password).await.map_err(|_| unknown())?;
    checked(&client, input).await.map_err(|_| unknown())?;
    let status: Option<String> = client
        .query_one(
            "SELECT pg_catalog.pg_xact_status($1::text::xid8)",
            &[&commit.xid],
        )
        .await
        .map_err(|_| unknown())?
        .try_get(0)
        .map_err(|_| unknown())?;
    run.check().map_err(|_| unknown())?;
    match status.as_deref() {
        Some("committed") => Ok(proof(&commit)),
        Some("aborted") => Err(query_failed()),
        _ => Err(unknown()),
    }
}

/// Loads only a supported plain dump, as the dedicated database owner in a single transaction.
///
/// # Errors
///
/// The dump, ownership, empty target, or commit could not be established.
#[expect(clippy::too_many_lines, reason = "Keep the transaction, replay marker, and commit evidence in one sequence")]
pub fn postgres_plain_load(
    order: &VerifiedOrder,
    key: &Path,
    note: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<Value, Failure> {
    let input: Input = database_run::input(order)?;
    let credential: Login = database_run::secret(order, key)?;
    validate_names(&[&input.database, &input.owner])?;
    if input.run.user != "postgres"
        || input.identity.database_oid < 16384
        || input.identity.role_oid < 16384
    {
        return Err(mismatch());
    }
    let run = Run::attach(&input.run)?;
    if order.is_recovered() {
        return order.note().map_or_else(
            || Err(query_failed()),
            |record| {
                within(
                    run.deadline,
                    recover(&run, &input, &credential.password, record),
                )
            },
        );
    }
    let dump = read_file(&input)?;
    let tables = postgres_plain::parse(&dump)?;
    let mut record = None;
    let result =
        within(run.deadline, async {
            let owner = login_service(
                &run,
                &input.database,
                &input.owner,
                &credential.owner_password,
            )
            .await
            .map_err(|_| {
                Failure::new(
                    "postgres.load_login_failed",
                    "the database owner login failed",
                )
            })?;
            check_login(&owner, &input.database, &input.owner).await?;
            let proof_pid: i32 = owner
                .query_one("SELECT pg_catalog.pg_backend_pid()", &[])
                .await
                .map_err(|_| query_failed())?
                .try_get(0)
                .map_err(|_| query_failed())?;
            let client =
                login_service(&run, &input.database, "postgres", &credential.password).await?;
            check_login(&client, &input.database, "postgres").await?;
            client.batch_execute(
            "BEGIN; SET LOCAL search_path = pg_catalog, pg_temp; SET LOCAL lock_timeout = '3s';
             SET LOCAL synchronous_commit = on; SET LOCAL datestyle = 'ISO, YMD';
             SET LOCAL log_parameter_max_length = 0;
             SET LOCAL log_parameter_max_length_on_error = 0;
             LOCK TABLE pg_catalog.pg_class IN SHARE ROW EXCLUSIVE MODE",
        ).await.map_err(|_| query_failed())?;
            checked(&client, &input).await?;
            if count(&client).await? != 0 {
                return Err(Failure::new(
                    "postgres.load_not_empty",
                    "the target database already contains tables",
                ));
            }
            let guarded: bool = client
                .query_one(
                    "SELECT NOT EXISTS (SELECT FROM pg_catalog.pg_event_trigger)
                AND NOT EXISTS (SELECT FROM pg_catalog.pg_stat_activity
                    WHERE datid=$1 AND pid NOT IN ($2, pg_catalog.pg_backend_pid()))",
                    &[&input.identity.database_oid, &proof_pid],
                )
                .await
                .map_err(|_| query_failed())?
                .try_get(0)
                .map_err(|_| query_failed())?;
            if !guarded {
                return Err(Failure::new(
                    "postgres.load_in_use",
                    "the target database has a session or event trigger",
                ));
            }
            client
                .batch_execute(&format!(r#"SET LOCAL ROLE "{}""#, input.owner))
                .await
                .map_err(|_| query_failed())?;
            let expected = u16::try_from(tables.len()).map_err(|_| query_failed())?;
            for (name, data) in tables {
                table(&client, name, data).await?;
            }
            if count(&client).await? != i64::from(expected) {
                return Err(query_failed());
            }
            let xid: String = client
                .query_one("SELECT pg_catalog.pg_current_xact_id()::text", &[])
                .await
                .map_err(|_| query_failed())?
                .try_get(0)
                .map_err(|_| query_failed())?;
            let commit = Commit {
                xid,
                tables: expected,
                bytes_read: u64::try_from(dump.len()).map_err(|_| file_refused())?,
            };
            let evidence = json!(commit);
            run.check()?;
            note(&evidence).map_err(|_| query_failed())?;
            run.check()?;
            record = Some(evidence);
            client
                .batch_execute("COMMIT")
                .await
                .map_err(|_| unknown())?;
            Ok(proof(&commit))
        });
    if let (Err(_), Some(record)) = (&result, record) {
        return within(
            run.deadline,
            recover(&run, &input, &credential.password, &record),
        );
    }
    result
}
