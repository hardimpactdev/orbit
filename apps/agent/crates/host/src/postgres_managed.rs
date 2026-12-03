//! Fixed catalog read and an integer assignment to one row of a plain PostgreSQL table.

use std::future::{poll_fn, Future};
use std::net::TcpStream;
use std::path::Path;
use std::time::Instant;

use orbit_executor_core::{order::VerifiedOrder, seal};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::{types::Type, Client, Config, NoTls};

use crate::database_run::{self, Login, Run, Target};
use crate::mysql::identifier;
use crate::{invalid, Failure};

const QUERY_FAILED: &str = "postgres.query_failed";
const MAX_CATALOG_BYTES: usize = 44_000;
const SERVER_EPOCH: &str = "(extract(epoch FROM pg_postmaster_start_time()) * 1000000)::bigint";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    run: Target,
    database: String,
    selector: Selector,
    seal_to: String,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Selector {
    TablesCurrentSchema,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    run: Target,
    database: String,
    schema: String,
    table: String,
    key_column: String,
    value_column: String,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assignment {
    password: String,
    key: i64,
    value: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    xid: u64,
    server_epoch: i64,
    database_oid: u32,
    row_count: u8,
}

/// Reads the current schema's table names and seals the typed answer to the named key.
///
/// # Errors
///
/// The order, run, authenticated login, bounded read or recipient could not be verified.
pub fn postgres_catalog_read(order: &VerifiedOrder, key_path: &Path) -> Result<Value, Failure> {
    let input: Catalog = database_run::input(order)?;
    let Selector::TablesCurrentSchema = input.selector;
    validate_names(&[&input.database, &input.run.user])?;
    if !seal::contributory(&input.seal_to) {
        return Err(invalid("invalid catalog recipient"));
    }
    let credential: Login = database_run::secret(order, key_path)?;
    let run = Run::attach(&input.run)?;
    let tables = within(run.deadline, async {
        let client = login(&run, &input.database, &credential.password).await?;
        catalog_tables(&client, &input.database, &input.run.user).await
    })?;
    run.check()?;
    let sealed =
        seal::seal(&input.seal_to, &catalog_payload(&tables)?).map_err(|_| query_failed())?;
    Ok(
        json!({"id": input.run.id, "started_at": input.run.started_at, "database": input.database, "sealed": sealed}),
    )
}

fn catalog_payload(tables: &[String]) -> Result<Vec<u8>, Failure> {
    let mut budget = MAX_CATALOG_BYTES - 64; // JSON keys, brackets and the truncation flag.
    let mut count = 0;
    for table in tables.iter().take(500) {
        let size = serde_json::to_vec(table).map_err(|_| query_failed())?.len() + 1;
        let Some(left) = budget.checked_sub(size) else {
            break;
        };
        budget = left;
        count += 1;
    }
    serde_json::to_vec(&json!({"tables": &tables[..count], "truncated": count < tables.len()}))
        .map_err(|_| query_failed())
}

/// Assigns one integer column by a single integer primary key and journals commit evidence before COMMIT.
///
/// # Errors
///
/// The assignment was refused or failed, or authoritative commit evidence is unavailable.
pub fn postgres_row_update(
    order: &VerifiedOrder,
    key_path: &Path,
    note: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<Value, Failure> {
    if order.is_recovered() {
        let Some(record) = order.note() else {
            // The client can never receive COMMIT before the evidence note is durable.
            return Err(query_failed());
        };
        return recover_order(order, key_path, record);
    }

    let input: Update = database_run::input(order)?;
    validate_names(&[
        &input.database,
        &input.run.user,
        &input.schema,
        &input.table,
        &input.key_column,
        &input.value_column,
    ])?;
    if input.key_column == input.value_column {
        return Err(invalid(
            "the assignment column must differ from the primary key",
        ));
    }
    let assignment: Assignment = database_run::secret(order, key_path)?;
    let run = Run::attach(&input.run)?;
    let mut committing = None;
    let result = within(run.deadline, async {
        let client = login(&run, &input.database, &assignment.password).await?;
        let evidence = apply_update(&client, &input, &assignment).await?;
        run.check()?;
        note(&serde_json::to_value(&evidence).map_err(|_| query_failed())?).map_err(|_| {
            Failure::new(
                "postgres.record_failed",
                "the commit evidence could not be recorded",
            )
        })?;
        run.check()?;
        committing = Some(evidence);
        client.batch_execute("COMMIT").await.map_err(|_| unknown())
    });
    match (result, committing) {
        (Ok(()), Some(evidence)) => Ok(committed_answer(&evidence)),
        (Err(_), Some(evidence)) => {
            transaction_status(&run, &input, &assignment.password, &evidence)
        }
        (Err(failure), None) => Err(failure),
        (Ok(()), None) => Err(unknown()),
    }
}

async fn catalog_tables(
    client: &Client,
    database: &str,
    user: &str,
) -> Result<Vec<String>, Failure> {
    client
        .batch_execute("BEGIN READ ONLY")
        .await
        .map_err(|_| query_failed())?;
    check_login(client, database, user).await?;
    let rows = client.query(
        "SELECT tablename::text FROM pg_catalog.pg_tables WHERE schemaname = pg_catalog.current_schema()          ORDER BY tablename LIMIT 501",
        &[],
    ).await.map_err(|_| query_failed())?;
    client
        .batch_execute("ROLLBACK")
        .await
        .map_err(|_| query_failed())?;
    rows.iter()
        .map(|row| row.try_get(0).map_err(|_| query_failed()))
        .collect()
}

async fn apply_update(
    client: &Client,
    input: &Update,
    assignment: &Assignment,
) -> Result<Evidence, Failure> {
    client.batch_execute("BEGIN; SET LOCAL search_path = pg_catalog, pg_temp;         SET LOCAL synchronous_commit = on; SET LOCAL log_parameter_max_length_on_error = 0").await.map_err(|_| query_failed())?;
    check_login(client, &input.database, &input.run.user).await?;
    require_private_parameters(client).await?;
    client
        .batch_execute(&guard_sql(input))
        .await
        .map_err(|_| query_failed())?;
    let Update {
        schema,
        table,
        key_column,
        value_column,
        ..
    } = input;
    let relation = format!(r#""{schema}"."{table}""#);
    let change = format!(
        r#"UPDATE ONLY {relation} SET "{value_column}" = $1 WHERE "{key_column}" = $2 RETURNING 1"#
    );
    let rows = client
        .query_typed(
            &change,
            &[
                (&assignment.value, Type::INT8),
                (&assignment.key, Type::INT8),
            ],
        )
        .await
        .map_err(|_| query_failed())?;
    let row_count = match rows.len() {
        0 => 0,
        1 => {
            let read = format!(
                r#"SELECT "{value_column}"::bigint FROM ONLY {relation} WHERE "{key_column}" = $1"#
            );
            let held = client
                .query_typed(&read, &[(&assignment.key, Type::INT8)])
                .await
                .map_err(|_| query_failed())?;
            if !matches!(held.as_slice(), [row] if row.try_get::<_, i64>(0).is_ok_and(|value| value == assignment.value))
            {
                return Err(query_failed());
            }
            1
        }
        _ => return Err(query_failed()),
    };
    let row = client.query_one(
        &format!("SELECT pg_current_xact_id()::text, {SERVER_EPOCH}, oid FROM pg_database WHERE datname = current_database()"),
        &[],
    ).await.map_err(|_| query_failed())?;
    let xid = row
        .try_get::<_, &str>(0)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or_else(query_failed)?;
    let server_epoch = row.try_get(1).map_err(|_| query_failed())?;
    let database_oid = row.try_get(2).map_err(|_| query_failed())?;
    checked_evidence(Evidence {
        xid,
        server_epoch,
        database_oid,
        row_count,
    })
    .ok_or_else(query_failed)
}

// Parameter logging is a server setting. Refuse verbose logging before sending operands.
async fn require_private_parameters(client: &Client) -> Result<(), Failure> {
    let row = client
        .query_one(
            "SELECT current_setting('log_parameter_max_length') = '0' OR
         (current_setting('log_statement') = 'none' AND
          current_setting('log_min_duration_statement') = '-1' AND
          current_setting('log_min_duration_sample') = '-1' AND
          current_setting('log_transaction_sample_rate') = '0')",
            &[],
        )
        .await
        .map_err(|_| query_failed())?;
    if row.try_get(0).map_err(|_| query_failed())? {
        Ok(())
    } else {
        Err(Failure::new(
            "postgres.parameter_logging",
            "the server may log bind parameters",
        ))
    }
}

fn recover_order(order: &VerifiedOrder, key_path: &Path, record: &Value) -> Result<Value, Failure> {
    let evidence = evidence(&record.to_string()).ok_or_else(unknown)?;
    let input: Update = database_run::input(order).map_err(|_| unknown())?;
    let assignment: Assignment = database_run::secret(order, key_path).map_err(|_| unknown())?;
    let run = Run::attach(&input.run).map_err(|_| unknown())?;
    transaction_status(&run, &input, &assignment.password, &evidence)
}

fn transaction_status(
    run: &Run<'_>,
    input: &Update,
    password: &str,
    evidence: &Evidence,
) -> Result<Value, Failure> {
    let read = within(run.deadline, async {
        let client = login(run, &input.database, password).await?;
        client
            .batch_execute("BEGIN READ ONLY; SET LOCAL search_path = pg_catalog, pg_temp")
            .await
            .map_err(|_| unknown())?;
        check_login(&client, &input.database, &input.run.user).await?;
        let status = read_status(&client, evidence).await?;
        client
            .batch_execute("ROLLBACK")
            .await
            .map_err(|_| unknown())?;
        run.check()?;
        Ok(status)
    });
    match read {
        Ok(Some(status)) if status == "committed" => Ok(committed_answer(evidence)),
        Ok(Some(status)) if status == "aborted" => Err(query_failed()),
        _ => Err(unknown()),
    }
}

async fn read_status(client: &Client, evidence: &Evidence) -> Result<Option<String>, Failure> {
    let xid = evidence.xid.to_string();
    let row = client.query_one(
        &format!("SELECT CASE WHEN {SERVER_EPOCH} = $1 AND oid = $2 THEN pg_xact_status($3::text::xid8) END
                  FROM pg_database WHERE datname = current_database()"),
        &[&evidence.server_epoch, &evidence.database_oid, &xid],
    ).await.map_err(|_| unknown())?;
    row.try_get(0).map_err(|_| unknown())
}

fn evidence(frame: &str) -> Option<Evidence> {
    checked_evidence(serde_json::from_str(frame).ok()?)
}

fn checked_evidence(record: Evidence) -> Option<Evidence> {
    (record.xid >= 3 && record.server_epoch > 0 && record.database_oid > 0 && record.row_count <= 1)
        .then_some(record)
}

fn committed_answer(record: &Evidence) -> Value {
    json!({"committed": true, "row_count": record.row_count})
}

pub(crate) fn validate_names(names: &[&str]) -> Result<(), Failure> {
    if names.iter().all(|name| identifier(name, 63)) {
        Ok(())
    } else {
        Err(invalid("invalid PostgreSQL identifier"))
    }
}

pub(crate) async fn check_login(client: &Client, database: &str, user: &str) -> Result<(), Failure> {
    let row = client
        .query_one(
            "SELECT current_database()::text, session_user::text, current_user::text",
            &[],
        )
        .await
        .map_err(|_| query_failed())?;
    let observed = row.try_get::<_, &str>(0).ok() == Some(database)
        && row.try_get::<_, &str>(1).ok() == Some(user)
        && row.try_get::<_, &str>(2).ok() == Some(user);
    if observed {
        Ok(())
    } else {
        Err(query_failed())
    }
}

fn guard_sql(input: &Update) -> String {
    let Update {
        schema,
        table,
        key_column,
        value_column,
        ..
    } = input;
    let relation = format!(r#""{schema}"."{table}""#);
    format!("
LOCK TABLE ONLY {relation} IN SHARE ROW EXCLUSIVE MODE;
DO $$
DECLARE
    rel oid := '{relation}'::regclass;
    pk smallint;
    target smallint;
BEGIN
    SELECT attnum INTO pk FROM pg_attribute
    WHERE attrelid = rel AND attname = '{key_column}' AND attnum > 0 AND NOT attisdropped
      AND atttypid IN ('int2'::regtype, 'int4'::regtype, 'int8'::regtype);
    SELECT attnum INTO target FROM pg_attribute
    WHERE attrelid = rel AND attname = '{value_column}' AND attnum > 0 AND NOT attisdropped
      AND atttypid IN ('int2'::regtype, 'int4'::regtype, 'int8'::regtype);
    IF target IS NULL OR pk IS NULL OR NOT EXISTS (
        SELECT FROM pg_class WHERE oid = rel AND oid >= 16384 AND relkind = 'r' AND relpersistence = 'p' AND NOT relispartition
          AND relam = (SELECT oid FROM pg_am WHERE amname = 'heap')
          AND NOT relrowsecurity AND relowner = session_user::regrole
    ) OR NOT EXISTS (
        SELECT FROM pg_constraint WHERE conrelid = rel AND contype = 'p'
          AND conkey = ARRAY[pk] AND NOT condeferrable AND convalidated
    ) OR EXISTS (
        SELECT FROM pg_constraint WHERE (conrelid = rel AND contype NOT IN ('p', 'n')) OR confrelid = rel
    ) OR EXISTS (
        SELECT FROM pg_attribute WHERE attrelid = rel AND (attgenerated <> '' OR (attnum = target AND attidentity <> ''))
    ) OR EXISTS (SELECT FROM pg_inherits WHERE inhrelid = rel OR inhparent = rel)
      OR EXISTS (SELECT FROM pg_trigger WHERE tgrelid = rel)
      OR EXISTS (SELECT FROM pg_rewrite WHERE ev_class = rel)
      OR EXISTS (
        SELECT FROM pg_index i JOIN pg_class idx ON idx.oid = i.indexrelid
        JOIN pg_am am ON am.oid = idx.relam
        WHERE i.indrelid = rel AND ((i.indisunique AND NOT i.indisprimary) OR i.indexprs IS NOT NULL OR i.indpred IS NOT NULL OR am.amname <> 'btree'
          OR EXISTS (SELECT FROM unnest(i.indclass) AS classes(class_oid)
            JOIN pg_opclass op ON op.oid = classes.class_oid
            WHERE op.opcnamespace <> 'pg_catalog'::regnamespace OR op.oid >= 16384))
    ) THEN
        RAISE EXCEPTION 'table shape refused';
    END IF;
END $$ LANGUAGE plpgsql;")
}

pub(crate) fn within<T>(
    deadline: Instant,
    work: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    within_or(deadline, work, query_failed)
}

pub(crate) fn within_or<T>(
    deadline: Instant,
    work: impl Future<Output = Result<T, Failure>>,
    timed_out: impl FnOnce() -> Failure,
) -> Result<T, Failure> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| query_failed())?;
    runtime.block_on(async {
        tokio::time::timeout_at(deadline.into(), work)
            .await
            .map_err(|_| timed_out())?
    })
}

pub(crate) async fn login(run: &Run<'_>, database: &str, password: &str) -> Result<Client, Failure> {
    database_run::validate_password(password)?;
    let client = connect(run.connect()?, database, &run.target.user, password).await?;
    run.check()?;
    Ok(client)
}

pub(crate) async fn login_service(run: &Run<'_>, database: &str, user: &str, password: &str) -> Result<Client, Failure> {
    database_run::validate_password(password)?;
    let client = connect(run.connect_service()?, database, user, password).await?;
    run.check()?;
    Ok(client)
}

async fn connect(
    stream: TcpStream,
    database: &str,
    user: &str,
    password: &str,
) -> Result<Client, Failure> {
    stream.set_nonblocking(true).map_err(|_| query_failed())?;
    let stream = tokio::net::TcpStream::from_std(stream).map_err(|_| query_failed())?;
    connect_stream(stream, database, user, password).await
}

pub(crate) async fn connect_stream(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    database: &str,
    user: &str,
    password: &str,
) -> Result<Client, Failure> {
    let (client, mut connection) = Config::new()
        .user(user)
        .dbname(database)
        .password(password)
        .options("-c statement_timeout=30000 -c idle_in_transaction_session_timeout=30000")
        .connect_raw(stream, NoTls)
        .await
        .map_err(|_| query_failed())?;
    tokio::spawn(async move {
        // Poll explicitly so database notices and connection diagnostics never reach the logger.
        while let Some(Ok(_)) = poll_fn(|context| connection.poll_message(context)).await {}
    });
    Ok(client)
}

pub(crate) fn query_failed() -> Failure {
    Failure::new(QUERY_FAILED, "the guarded PostgreSQL query failed")
}

fn unknown() -> Failure {
    Failure::new(
        "postgres.write_outcome_unknown",
        "the PostgreSQL transaction outcome could not be verified",
    )
}

#[cfg(test)]
mod tests {
    use super::{
        apply_update, catalog_payload, catalog_tables, committed_answer, connect, evidence,
        read_status, validate_names, within, Assignment, Target, Update,
    };
    use serde_json::json;

    #[test]
    fn only_the_database_transaction_and_count_reach_the_journal() {
        let record = evidence(r#"{"xid":4294967300,"server_epoch":1700000000000000,"database_oid":16385,"row_count":1}"#)
            .expect("commit evidence for one row");
        assert_eq!(
            committed_answer(&record),
            json!({"committed": true, "row_count": 1})
        );
        assert_eq!(record.xid, 4_294_967_300);
        assert!(evidence(r#"{"xid":4,"server_epoch":1,"database_oid":5,"row_count":2}"#).is_none());
        assert!(evidence(
            r#"{"xid":4,"server_epoch":1,"database_oid":5,"row_count":0,"value":342}"#
        )
        .is_none());
    }

    #[test]
    fn catalog_limits_encoded_bytes_as_well_as_rows() {
        let names = vec!["\u{1}".repeat(63); 500];
        let payload = catalog_payload(&names).expect("catalog payload");
        assert!(payload.len() <= super::MAX_CATALOG_BYTES);
        let value: serde_json::Value = serde_json::from_slice(&payload).expect("JSON catalog");
        assert_eq!(value["truncated"], true);
        assert!(value["tables"].as_array().expect("names").len() < 500);
    }

    #[test]
    fn identifiers_cannot_supply_sql_or_client_commands() {
        assert!(validate_names(&["a_schema", "T1", "last_value"]).is_ok());
        assert!(validate_names(&["a.b"]).is_err());
        assert!(validate_names(&["a`"]).is_err());
        assert!(validate_names(&["a' OR true"]).is_err());
        assert!(validate_names(&["a\n\\quit"]).is_err());
    }

    #[test]
    #[ignore = "requires a disposable PostgreSQL database with the slice_b SCRAM login and owner"]
    fn postgres_round_trip() {
        use std::{
            net::TcpStream,
            time::{Duration, Instant},
        };

        let endpoint = std::env::var("SLICE_B_POSTGRES_ENDPOINT")
            .expect("disposable PostgreSQL socket address");
        let password =
            std::env::var("SLICE_B_POSTGRES_PASSWORD").expect("disposable PostgreSQL password");
        within(Instant::now() + Duration::from_secs(30), async {
            let client = connect(
                TcpStream::connect(&endpoint).expect("connect"),
                "slice_b",
                "slice_b",
                &password,
            )
            .await?;
            client
                .batch_execute(
                    "CREATE TABLE public.slice_b_rows (id integer PRIMARY KEY, score smallint);
                                  INSERT INTO public.slice_b_rows VALUES (1, 2), (2, 8)",
                )
                .await
                .expect("seed rows");
            let input = Update {
                run: Target {
                    id: String::new(),
                    started_at: String::new(),
                    port: 0,
                    user: "slice_b".into(),
                },
                database: "slice_b".into(),
                schema: "public".into(),
                table: "slice_b_rows".into(),
                key_column: "id".into(),
                value_column: "score".into(),
                _sealed: String::new(),
            };
            assert_eq!(
                catalog_tables(&client, "slice_b", "slice_b").await?,
                ["slice_b_rows"]
            );
            let mut assignment = Assignment {
                password,
                key: 1,
                value: 42,
            };
            let committed = apply_update(&client, &input, &assignment).await?;
            assert_eq!(committed.row_count, 1);
            client.batch_execute("COMMIT").await.expect("commit");
            assert_eq!(
                read_status(&client, &committed).await?.as_deref(),
                Some("committed")
            );

            assignment.value = 122;
            let rolled_back = apply_update(&client, &input, &assignment).await?;
            client.batch_execute("ROLLBACK").await.expect("rollback");
            assert_eq!(
                read_status(&client, &rolled_back).await?.as_deref(),
                Some("aborted")
            );

            assignment.key = -1;
            assert_eq!(
                apply_update(&client, &input, &assignment).await?.row_count,
                0
            );
            client.batch_execute("COMMIT").await.expect("empty commit");
            client
                .batch_execute("ALTER TABLE public.slice_b_rows ADD CHECK (score > 0)")
                .await
                .expect("add guard fixture");
            assert!(apply_update(&client, &input, &assignment).await.is_err());
            client
                .batch_execute("ROLLBACK")
                .await
                .expect("rollback refused update");
            let scores: Vec<i16> = client
                .query("SELECT score FROM public.slice_b_rows ORDER BY id", &[])
                .await
                .expect("read rows")
                .iter()
                .map(|row| row.get(0))
                .collect();
            assert_eq!(scores, [42, 8]);
            client
                .batch_execute("DROP TABLE public.slice_b_rows")
                .await
                .expect("clean up");
            Ok(())
        })
        .expect("PostgreSQL primitive round trip");
    }
}
