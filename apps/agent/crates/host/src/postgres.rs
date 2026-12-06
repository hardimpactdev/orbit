//! `postgres.dump` and `postgres.restore`: one snapshot of one `PostgreSQL` database's `public` base tables, written to a
//! private file or loaded back, through one sqlx session in the executor's own process (no client program starts). The
//! Gateway names the session and the database.
//!
//! The password is read from the file the order names. It stays in this process: it is never an argument, never in a
//! child's environment, and never copied into a receipt, a result or a log line.

use serde::Deserialize;

use crate::mysql::{checked_session, identifier, read_password};
use crate::snapshot::{
    checked_slug, encode_snapshot, hex_encode, load_snapshot, parse_flagged_row, postgres_type,
    publish_snapshot, too_many_rows, too_many_tables, unreadable, Client, Dumped, Engine, Origin,
    Shot, ShotColumn, ShotTable, SnapshotCodes, MAX_COLUMNS, MAX_ROWS, MAX_TABLES,
    SCHEMA_UNSUPPORTED,
};
use crate::{parse, Failure, System};

const PASSWORD: &str = "postgres.password_unreadable";
/// A `PostgreSQL` identifier holds at most 63 bytes (`NAMEDATALEN` minus one).
const MAX_NAME: usize = 63;

fn name(value: &str, label: &str) -> Result<String, Failure> {
    if identifier(value, MAX_NAME) {
        Ok(value.to_owned())
    } else {
        Err(crate::invalid(&format!(
            "{label} is not one unquoted identifier"
        )))
    }
}


const DUMP_FAILED: &str = "postgres.dump_failed";
const RESTORE_FAILED: &str = "postgres.restore_failed";
const DIGEST_MISMATCH: &str = "postgres.digest_mismatch";
const ARTIFACT_CORRUPT: &str = "postgres.artifact_corrupt";
const ENGINE_MISMATCH: &str = "postgres.engine_mismatch";
const SOURCE_MISMATCH: &str = "postgres.source_mismatch";
const SCHEMA: &str = "postgres.schema_unsupported";
/// The only schema a snapshot reads or writes.
const SCHEMA_NAME: &str = "public";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DumpInput {
    host: String,
    port: u16,
    user: String,
    password_file: String,
    catalog: String,
    server: String,
    connection: String,
    database: String,
    path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreInput {
    host: String,
    port: u16,
    user: String,
    password_file: String,
    catalog: String,
    server: String,
    connection: String,
    database: String,
    source: String,
    path: String,
    sha256: String,
}

struct Live {
    names: Vec<String>,
    shot: Option<Shot>,
}

/// Writes one snapshot of one database. One client reads every admitted table inside one consistent snapshot. A file that
/// already holds the same bytes at mode `0600` answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `postgres.password_unreadable`, `postgres.schema_unsupported`, `postgres.dump_failed`.
pub fn postgres_dump(_system: &impl System, input: &serde_json::Value) -> Result<Dumped, Failure> {
    let parsed: DumpInput = parse(input)?;
    let server = checked_slug(&parsed.server, "server")?;
    let connection = checked_slug(&parsed.connection, "connection")?;
    let session = connect(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
        &parsed.database,
    )?;
    let mut client = session.open(DUMP_FAILED)?;
    let live = read_live(&mut client, DUMP_FAILED)?;
    client.close()?;
    let Some(shot) = live.shot else {
        return Err(Failure::new(SCHEMA, SCHEMA_UNSUPPORTED));
    };
    let bytes = encode_snapshot(
        &Origin {
            engine: "postgres",
            server: &server,
            connection: &connection,
            database: &session.database,
        },
        &shot,
        MAX_NAME,
        postgres_type,
    )
    .map_err(|()| Failure::new(DUMP_FAILED, "the snapshot cannot be written"))?;
    publish_snapshot(&parsed.path, &bytes, DUMP_FAILED)
}

/// Replaces the named database's base tables in schema `public` with the snapshot. The digest, the engine, the server, the
/// connection and the source are checked before a client runs. The load, the check and the swap are one transaction. A
/// database that already holds the snapshot answers 0.
///
/// # Errors
///
/// `host.input_invalid`, `postgres.password_unreadable`, `postgres.digest_mismatch`, `postgres.artifact_corrupt`,
/// `postgres.engine_mismatch`, `postgres.source_mismatch`, `postgres.restore_failed` or `postgres.not_converged`.
pub fn postgres_restore(_system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let parsed: RestoreInput = parse(input)?;
    let server = checked_slug(&parsed.server, "server")?;
    let connection = checked_slug(&parsed.connection, "connection")?;
    let source = name(&parsed.source, "source")?;
    let shot = load_snapshot(
        &parsed.path,
        &parsed.sha256,
        &Origin {
            engine: "postgres",
            server: &server,
            connection: &connection,
            database: &source,
        },
        MAX_NAME,
        postgres_type,
        SnapshotCodes {
            corrupt: ARTIFACT_CORRUPT,
            digest: DIGEST_MISMATCH,
            engine: ENGINE_MISMATCH,
            source: SOURCE_MISMATCH,
        },
    )?;
    let session = connect(
        &parsed.host,
        parsed.port,
        &parsed.user,
        &parsed.password_file,
        &parsed.catalog,
        &parsed.database,
    )?;
    let mut client = session.open(RESTORE_FAILED)?;
    let live = read_live(&mut client, RESTORE_FAILED)?;
    client.close()?;
    if live.shot.as_ref() == Some(&shot) {
        return Ok(0);
    }
    let staging = fresh_names(&live.names, shot.tables.len(), RESTORE_FAILED)?;
    let mut client = session.open(RESTORE_FAILED)?;
    let applied = apply_postgres(&mut client, &live.names, &staging, &shot);
    if let Err(failure) = applied {
        let _ = client.exec("ROLLBACK");
        drop(client);
        return Err(failure);
    }
    client.close()?;
    let mut client = session.open(RESTORE_FAILED)?;
    let after = read_live(&mut client, RESTORE_FAILED)?;
    client.close()?;
    if after.shot.as_ref() != Some(&shot) {
        return Err(Failure::new(
            "postgres.not_converged",
            "the database did not hold the snapshot",
        ));
    }
    Ok(1)
}

/// One `PostgreSQL` login: where, as whom, and on which database. The catalog is checked as before; the session opens on
/// the database itself, as the client's `--dbname` did.
struct Session {
    host: String,
    port: u16,
    user: String,
    password: String,
    database: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.password);
    }
}

impl Session {
    fn open(&self, code: &'static str) -> Result<Client, Failure> {
        Client::open(
            Engine::Postgres,
            &self.host,
            self.port,
            &self.user,
            &self.password,
            &self.database,
            code,
        )
    }
}

fn connect(
    host: &str,
    port: u16,
    user: &str,
    password_file: &str,
    catalog: &str,
    database: &str,
) -> Result<Session, Failure> {
    checked_session(host, port, user, catalog, MAX_NAME)?;
    let database = name(database, "database")?;
    let password = read_password(password_file, PASSWORD)?;
    Ok(Session {
        host: host.to_owned(),
        port,
        user: user.to_owned(),
        password,
        database,
    })
}

fn read_live(client: &mut Client, code: &'static str) -> Result<Live, Failure> {
    client.exec("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")?;
    let listed = client.exec("SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE' ORDER BY table_name")?;
    if listed.len() > MAX_TABLES {
        return Err(too_many_tables(code));
    }
    let mut names = Vec::new();
    let mut tables = Vec::new();
    let mut admitted = true;
    let mut previous = String::new();
    for row in listed {
        let name = table_name(&row, code)?;
        if name.as_str() <= previous.as_str() {
            return Err(unreadable(code));
        }
        previous.clone_from(&name);
        names.push(name.clone());
        if !admitted {
            continue;
        }
        match read_table(client, &name, code)? {
            Some(table) => tables.push(table),
            None => admitted = false,
        }
    }
    client.exec("COMMIT")?;
    Ok(Live {
        names,
        shot: admitted.then_some(Shot { tables }),
    })
}

fn table_name(row: &[String], code: &'static str) -> Result<String, Failure> {
    let [name] = row else {
        return Err(unreadable(code));
    };
    if !identifier(name, MAX_NAME) {
        return Err(unreadable(code));
    }
    Ok(name.clone())
}

fn read_table(
    client: &mut Client,
    table: &str,
    code: &'static str,
) -> Result<Option<ShotTable>, Failure> {
    if !zero(
        client,
        &format!("SELECT COUNT(*) FROM information_schema.table_constraints WHERE table_schema = 'public' AND table_name = '{table}'"),
        code,
    )? || !zero(
        client,
        &format!("SELECT COUNT(*) FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'public' AND c.relname = '{table}'"),
        code,
    )? {
        return Ok(None);
    }
    let described = client.exec(&format!("SELECT column_name, data_type, is_nullable, CASE WHEN column_default IS NULL THEN 'NULL' ELSE column_default END, is_identity, COALESCE(character_maximum_length::text, ''), COALESCE(numeric_precision::text, ''), COALESCE(numeric_scale::text, ''), COALESCE(datetime_precision::text, ''), COALESCE(is_generated, 'NEVER'), COALESCE(domain_name, '') FROM information_schema.columns WHERE table_schema = 'public' AND table_name = '{table}' ORDER BY ordinal_position"))?;
    if described.is_empty() || described.len() > MAX_COLUMNS {
        return Err(unreadable(code));
    }
    let mut columns = Vec::new();
    for row in &described {
        match admit_column(row, &columns, code)? {
            Some(column) => columns.push(column),
            None => return Ok(None),
        }
    }
    let rows = read_rows(client, table, &columns, code)?;
    Ok(Some(ShotTable {
        name: table.to_owned(),
        collation: String::new(),
        columns,
        rows,
    }))
}

fn admit_column(
    row: &[String],
    columns: &[ShotColumn],
    code: &'static str,
) -> Result<Option<ShotColumn>, Failure> {
    if row.len() != 11 {
        return Err(unreadable(code));
    }
    let name = &row[0];
    let kind = &row[1];
    if !identifier(name, MAX_NAME) {
        return Err(unreadable(code));
    }
    if row[2] != "YES"
        || row[3] != "NULL"
        || row[4] != "NO"
        || row[9] != "NEVER"
        || !row[10].is_empty()
        || !postgres_type(kind)
        || !modifiers_fit(kind, &row[5..9])
        || columns.iter().any(|column| &column.name == name)
    {
        return Ok(None);
    }
    Ok(Some(ShotColumn {
        name: name.clone(),
        kind: kind.clone(),
        collation: String::new(),
    }))
}

fn modifiers_fit(kind: &str, fields: &[String]) -> bool {
    let [chars, precision, scale, datetime] = fields else {
        return false;
    };
    if !chars.is_empty() {
        return false;
    }
    match kind {
        "smallint" | "integer" | "bigint" => {
            datetime.is_empty() && (scale.is_empty() || scale == "0")
        }
        "boolean" | "text" | "date" => {
            precision.is_empty() && scale.is_empty() && datetime.is_empty()
        }
        "timestamp without time zone" => {
            precision.is_empty() && scale.is_empty() && (datetime.is_empty() || datetime == "6")
        }
        _ => false,
    }
}

fn read_rows(
    client: &mut Client,
    table: &str,
    columns: &[ShotColumn],
    code: &'static str,
) -> Result<Vec<Vec<Option<String>>>, Failure> {
    let fields = columns
        .iter()
        .map(postgres_expr)
        .collect::<Vec<_>>()
        .join(", ");
    let order = columns
        .iter()
        .map(|column| format!("\"{}\"", column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let listed = client.exec(&format!(
        "SELECT {fields} FROM \"{SCHEMA_NAME}\".\"{table}\" ORDER BY {order}"
    ))?;
    if listed.len() > MAX_ROWS {
        return Err(too_many_rows(code));
    }
    let mut rows = Vec::new();
    for row in &listed {
        rows.push(parse_flagged_row(row, columns.len(), code)?);
    }
    Ok(rows)
}

fn postgres_expr(column: &ShotColumn) -> String {
    let quoted = format!("\"{}\"", column.name);
    let rendered = if column.kind == "timestamp without time zone" {
        format!("to_char({quoted}, 'YYYY-MM-DD HH24:MI:SS.US')")
    } else if column.kind == "date" {
        format!("to_char({quoted}, 'YYYY-MM-DD')")
    } else {
        format!("{quoted}::text")
    };
    format!(
        "CASE WHEN {quoted} IS NULL THEN 'N' ELSE 'V' END, COALESCE(encode(convert_to({rendered}, 'UTF8'), 'hex'), '')"
    )
}

fn apply_postgres(
    client: &mut Client,
    current: &[String],
    staging: &[String],
    shot: &Shot,
) -> Result<(), Failure> {
    client.exec("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
    for (table, stage) in shot.tables.iter().zip(staging) {
        let defs = table
            .columns
            .iter()
            .map(|column| format!("\"{}\" {}", column.name, column.kind))
            .collect::<Vec<_>>()
            .join(", ");
        client.exec(&format!(
            "CREATE TABLE \"{SCHEMA_NAME}\".\"{stage}\" ({defs})"
        ))?;
        if !table.rows.is_empty() {
            client.exec(&insert_sql(stage, table))?;
        }
        let got = read_rows(client, stage, &table.columns, RESTORE_FAILED)?;
        if got != table.rows {
            return Err(Failure::new(
                "postgres.not_converged",
                "the staged table did not hold the snapshot",
            ));
        }
    }
    for name in current {
        client.exec(&format!("DROP TABLE \"{SCHEMA_NAME}\".\"{name}\""))?;
    }
    for (table, stage) in shot.tables.iter().zip(staging) {
        client.exec(&format!(
            "ALTER TABLE \"{SCHEMA_NAME}\".\"{stage}\" RENAME TO \"{}\"",
            table.name
        ))?;
    }
    for table in &shot.tables {
        let got = read_rows(client, &table.name, &table.columns, RESTORE_FAILED)?;
        if got != table.rows {
            return Err(Failure::new(
                "postgres.not_converged",
                "the staged table did not hold the snapshot",
            ));
        }
    }
    client.exec("COMMIT")?;
    Ok(())
}

fn insert_sql(table: &str, shot: &ShotTable) -> String {
    let names = shot
        .columns
        .iter()
        .map(|column| format!("\"{}\"", column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let values = shot
        .rows
        .iter()
        .map(|row| {
            let fields = row
                .iter()
                .zip(&shot.columns)
                .map(|(value, column)| postgres_literal(&column.kind, value.as_ref()))
                .collect::<Vec<_>>()
                .join(", ");
            format!("({fields})")
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("INSERT INTO \"{SCHEMA_NAME}\".\"{table}\" ({names}) VALUES {values}")
}

fn postgres_literal(kind: &str, value: Option<&String>) -> String {
    let Some(text) = value else {
        return "NULL".to_owned();
    };
    format!(
        "CAST(convert_from(decode('{}', 'hex'), 'UTF8') AS {kind})",
        hex_encode(text)
    )
}

fn zero(client: &mut Client, sql: &str, code: &'static str) -> Result<bool, Failure> {
    let rows = client.exec(sql)?;
    let [row] = rows.as_slice() else {
        return Err(unreadable(code));
    };
    let [value] = row.as_slice() else {
        return Err(unreadable(code));
    };
    if value == "0" {
        Ok(true)
    } else if value.bytes().all(|byte| byte.is_ascii_digit()) {
        Ok(false)
    } else {
        Err(unreadable(code))
    }
}

fn fresh_names(
    blocked: &[String],
    count: usize,
    code: &'static str,
) -> Result<Vec<String>, Failure> {
    let mut names = Vec::new();
    let mut n = 0_u32;
    while names.len() < count {
        let candidate = format!("s{n:08x}");
        n = n.checked_add(1).ok_or_else(|| unreadable(code))?;
        if blocked.iter().any(|name| name == &candidate)
            || names.iter().any(|name| name == &candidate)
        {
            continue;
        }
        names.push(candidate);
    }
    Ok(names)
}
