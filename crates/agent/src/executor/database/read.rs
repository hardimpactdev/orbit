//! The calls `database.tables`, `database.schema` and `database.query` ([`orbit_proto::rpc`]) and the order
//! `database.write`: one bounded statement as the connection's own login, through sqlx.
//!
//! Ported from the old Orbit agent's `sql_read.rs` (the session, the catalog queries and the row limits) and the old
//! Rust Gateway's `families/database/read.rs` (`shape`: PHP's result for each mode, its JSON limits and the password
//! redaction), both on `feat/gateway-rust-migration`, for PostgreSQL. The SQL checks are in [`super::sql`].
//!
//! A read runs inside a READ ONLY transaction with a statement limit and is rolled back. Values come back as the
//! server's text (the simple query protocol); SQL NULL stays null. A write runs the one statement and answers only the
//! affected row count.

use futures::TryStreamExt as _;
use orbit_proto::rpc::{
    Column, DatabaseLogin, DatabaseQuery, DatabaseSchema, DatabaseTables, QueryRows, SchemaTable,
    SchemaTables, SqlDriver, TableNames,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::mysql::{MySqlConnection, MySqlDatabaseError, MySqlRow};
use sqlx::postgres::{PgConnection, PgRow};
use sqlx::{
    AssertSqlSafe, Column as _, Connection as _, Executor as _, Row as _, SqlSafeStr as _,
    Statement as _, ValueRef as _,
};
use zeroize::Zeroize as _;

use super::super::roles::database::Driver;
use super::{session, sql, valid_name_max};

/// The most rows one read takes from the server; one more marks it truncated.
const ROW_LIMIT: usize = 500;
/// The most bytes of values one read takes from the server.
const OUTPUT_LIMIT: usize = 65_536;
/// PHP's limits on what a read answers (DatabaseRead): the rows' JSON and the whole result's JSON.
const ROWS_JSON_LIMIT: usize = 11_000;
const RESULT_JSON_LIMIT: usize = 15_000;
/// The server's statement limit, in milliseconds ([`orbit_proto::database_limits::SQL_STATEMENT`]).
const STATEMENT_TIMEOUT: &str = "25000";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Query,
    Tables,
    Schema,
}

/// The login an action uses: the server's driver, address, port and the connection's database, user and password.
struct Login {
    driver: Driver,
    address: std::net::Ipv4Addr,
    port: u16,
    database: String,
    user: String,
    password: String,
}

impl Drop for Login {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

fn login(input: &DatabaseLogin) -> Result<Login, String> {
    let driver = match input.driver {
        SqlDriver::Pgsql => Driver::Pgsql,
        SqlDriver::Mysql => Driver::Mysql,
    };
    let address = session::private_address(&input.address)?;
    if input.port == 0 {
        return Err("params.port must be between 1 and 65535".into());
    }
    let login = Login {
        driver,
        address,
        port: input.port,
        database: input.database.clone(),
        user: input.username.clone(),
        password: input.password.clone(),
    };
    if !valid_name_max(&login.database, driver.database_name_max()) {
        return Err("params.database is not a valid name".into());
    }
    let admin = match driver {
        Driver::Pgsql => "postgres",
        Driver::Mysql => "root",
        Driver::Redis => "default",
    };
    if !valid_name_max(&login.user, driver.login_name_max())
        || login.user.eq_ignore_ascii_case(admin)
    {
        return Err("params.username is not a valid login".into());
    }
    session::check_password(driver, &login.password)?;
    Ok(login)
}

const PG_TABLES: &str = "SELECT tablename AS name FROM pg_catalog.pg_tables WHERE schemaname = current_schema() ORDER BY tablename";
const MY_TABLES: &str = "SELECT TABLE_NAME AS name FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_NAME";

fn tables_sql(driver: Driver) -> &'static str {
    match driver {
        Driver::Mysql => MY_TABLES,
        Driver::Pgsql | Driver::Redis => PG_TABLES,
    }
}

/// One catalog query for every table's columns, in column order.
fn columns(driver: Driver) -> &'static str {
    match driver {
        Driver::Mysql => {
            "SELECT c.TABLE_NAME AS table_name, c.COLUMN_NAME AS name, c.COLUMN_TYPE AS type, \
             c.IS_NULLABLE = 'YES' AS nullable, c.COLUMN_DEFAULT AS default_value, \
             c.COLUMN_KEY = 'PRI' AS is_primary \
             FROM information_schema.COLUMNS c JOIN information_schema.TABLES t \
             ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME AND t.TABLE_TYPE = 'BASE TABLE' \
             WHERE c.TABLE_SCHEMA = DATABASE() ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION"
        }
        Driver::Pgsql | Driver::Redis => {
            "SELECT c.relname AS table_name, a.attname AS name, pg_catalog.format_type(a.atttypid, a.atttypmod) AS type, \
             NOT a.attnotnull AS nullable, pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) AS default_value, \
             COALESCE(i.indisprimary, false) AS is_primary FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c \
             ON c.oid = a.attrelid AND c.relkind IN ('r', 'p') AND c.relnamespace = pg_catalog.to_regnamespace(current_schema()) \
             LEFT JOIN pg_catalog.pg_attrdef ad ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum \
             LEFT JOIN pg_catalog.pg_index i ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) AND i.indisprimary \
             WHERE a.attnum > 0 AND NOT a.attisdropped ORDER BY c.relname, a.attnum"
        }
    }
}

/// A caller's read-only statement, checked by the SQL rules, without its trailing `;`.
fn query_statement(driver: Driver, sql: &str) -> Result<String, String> {
    let sql = sql::validate(driver, sql, false).map_err(|r| r.to_string())?;
    let sql = sql.trim_end();
    Ok(sql.strip_suffix(';').unwrap_or(sql).trim_end().to_owned())
}

/// What a read found: its column names and rows as text, in column order.
#[derive(Debug, Default, PartialEq, Eq)]
struct Rows {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    truncated: bool,
    bytes: usize,
}

impl Rows {
    /// Takes one row unless a limit is reached; then marks the read truncated and answers false.
    fn push(&mut self, row: Vec<Option<String>>) -> bool {
        let size = row
            .iter()
            .map(|value| value.as_ref().map_or(0, String::len))
            .sum::<usize>();
        if self.rows.len() >= ROW_LIMIT || self.bytes + size > OUTPUT_LIMIT {
            self.truncated = true;
            return false;
        }
        self.bytes += size;
        self.rows.push(row);
        true
    }
}

fn query_failed() -> String {
    "database.query_failed: the database read failed".into()
}

async fn execute(connection: &mut PgConnection, sql: &'static str) -> Result<(), String> {
    sqlx::raw_sql(sql)
        .execute(connection)
        .await
        .map(drop)
        .map_err(|_| query_failed())
}

fn row_columns(row: &PgRow) -> Vec<String> {
    row.columns()
        .iter()
        .map(|column| column.name().to_owned())
        .collect()
}

/// Every value of a simple-protocol row is text, or SQL NULL.
fn row_values(row: &PgRow) -> Result<Vec<Option<String>>, String> {
    (0..row.len())
        .map(|index| {
            let value = row.try_get_raw(index).map_err(|_| query_failed())?;
            if value.is_null() {
                return Ok(None);
            }
            value
                .as_str()
                .map(|text| Some(text.to_owned()))
                .map_err(|_| query_failed())
        })
        .collect()
}

/// Strict single-statement guard used when MySQL rejects `COM_STMT_PREPARE` with error 1295
/// (`ER_UNSUPPORTED_PS`, e.g. `SHOW`/`CREATE TABLE`): strips at most one trailing `;` and refuses
/// any remaining `;` anywhere in the text (ported from Orbit `sql_write.rs:576-581`).
fn strict_single_statement(sql: &str) -> Result<&str, String> {
    let trimmed = sql.trim_end();
    let text = trimmed.strip_suffix(';').unwrap_or(trimmed);
    if text.contains(';') {
        return Err(
            "database.sql_multiple_statements: Database inspection accepts one SQL statement."
                .into(),
        );
    }
    Ok(text)
}

fn is_mysql_unsupported_prepare(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db| db.try_downcast_ref::<MySqlDatabaseError>())
        .is_some_and(|my| my.number() == 1295)
}

async fn read_rows(
    connection: &mut PgConnection,
    statement: &str,
    mode: Mode,
) -> Result<Rows, String> {
    execute(connection, "BEGIN READ ONLY").await?;
    let outcome = async {
        // For caller-supplied SQL (`Mode::Query`), enforce single-statement execution via
        // PostgreSQL's extended-protocol Parse before running simple-protocol text fetch.
        let prepared_columns = if mode == Mode::Query {
            let prepared = (&mut *connection)
                .prepare(AssertSqlSafe(statement.to_owned()).into_sql_str())
                .await
                .map_err(|_| query_failed())?;
            Some(
                prepared
                    .columns()
                    .iter()
                    .map(|column| column.name().to_owned())
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        let mut rows = Rows::default();
        {
            let mut stream =
                sqlx::raw_sql(AssertSqlSafe(statement.to_owned())).fetch(&mut *connection);
            while let Some(row) = stream.try_next().await.map_err(|_| query_failed())? {
                if rows.columns.is_empty() {
                    rows.columns = row_columns(&row);
                }
                if !rows.push(row_values(&row)?) {
                    break;
                }
            }
        }
        if rows.rows.is_empty() {
            if let Some(cols) = prepared_columns {
                rows.columns = cols;
            } else if let Ok(prepared) = (&mut *connection)
                .prepare(AssertSqlSafe(statement.to_owned()).into_sql_str())
                .await
            {
                rows.columns = prepared
                    .columns()
                    .iter()
                    .map(|column| column.name().to_owned())
                    .collect();
            }
        }
        Ok(rows)
    }
    .await;
    let rollback = execute(connection, "ROLLBACK").await;
    match outcome {
        Ok(rows) => {
            rollback?;
            Ok(rows)
        }
        Err(err) => Err(err),
    }
}

async fn execute_my(connection: &mut MySqlConnection, sql: &'static str) -> Result<(), String> {
    sqlx::raw_sql(sql)
        .execute(connection)
        .await
        .map(drop)
        .map_err(|_| query_failed())
}

fn my_values(row: &MySqlRow) -> Result<Vec<Option<String>>, String> {
    (0..row.len())
        .map(|index| {
            row.try_get_unchecked::<Option<Vec<u8>>, _>(index)
                .map(|value| value.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
                .map_err(|_| query_failed())
        })
        .collect()
}

async fn read_rows_my(
    connection: &mut MySqlConnection,
    statement: &str,
    mode: Mode,
) -> Result<Rows, String> {
    execute_my(
        connection,
        "SET SESSION max_execution_time = 25000, SESSION lock_wait_timeout = 25, \
         SESSION innodb_lock_wait_timeout = 25",
    )
    .await?;
    execute_my(connection, "START TRANSACTION READ ONLY").await?;
    let outcome = async {
        // For caller-supplied SQL (`Mode::Query`), enforce single-statement execution via MySQL
        // `COM_STMT_PREPARE`, falling back on error 1295 (`ER_UNSUPPORTED_PS`) only under a strict
        // `;` ban (Orbit `sql_write.rs:565-585`).
        let (run_sql, prepared_columns) = if mode == Mode::Query {
            match (&mut *connection)
                .prepare(AssertSqlSafe(statement.to_owned()).into_sql_str())
                .await
            {
                Ok(prepared) => {
                    let cols = prepared
                        .columns()
                        .iter()
                        .map(|column| column.name().to_owned())
                        .collect::<Vec<_>>();
                    (statement.to_owned(), Some(cols))
                }
                Err(error) if is_mysql_unsupported_prepare(&error) => {
                    (strict_single_statement(statement)?.to_owned(), None)
                }
                Err(_) => return Err(query_failed()),
            }
        } else {
            (statement.to_owned(), None)
        };
        let mut rows = Rows::default();
        {
            let mut stream = sqlx::raw_sql(AssertSqlSafe(run_sql)).fetch(&mut *connection);
            while let Some(row) = stream.try_next().await.map_err(|_| query_failed())? {
                if rows.columns.is_empty() {
                    rows.columns = row
                        .columns()
                        .iter()
                        .map(|column| column.name().to_owned())
                        .collect();
                }
                if !rows.push(my_values(&row)?) {
                    break;
                }
            }
        }
        if rows.rows.is_empty()
            && let Some(cols) = prepared_columns
        {
            rows.columns = cols;
        }
        Ok(rows)
    }
    .await;
    let rollback = execute_my(connection, "ROLLBACK").await;
    match outcome {
        Ok(rows) => {
            rollback?;
            Ok(rows)
        }
        Err(err) => Err(err),
    }
}

/// Runs `statement` in `mode` as the login, in a READ ONLY transaction that is rolled back.
fn read(login: &Login, mode: Mode, statement: &str) -> Result<Rows, String> {
    match login.driver {
        Driver::Pgsql => {
            let options = session::pg_options(
                login.address,
                login.port,
                &login.user,
                &login.password,
                &login.database,
                Some(STATEMENT_TIMEOUT),
            );
            session::block_on(async {
                let mut connection = session::pg_connect(&options).await?;
                let rows = read_rows(&mut connection, statement, mode).await;
                let _ = connection.close().await;
                rows
            })?
        }
        Driver::Mysql => {
            let options = session::my_options(
                login.address,
                login.port,
                &login.user,
                &login.password,
                &login.database,
            );
            session::block_on(async {
                let mut connection = session::my_connect(&options).await?;
                let rows = read_rows_my(&mut connection, statement, mode).await;
                let _ = connection.close().await;
                rows
            })?
        }
        Driver::Redis => unreachable!("a login is SQL"),
    }
}

/// Refuses a result past PHP's whole-result JSON limit.
fn within_limit<T: serde::Serialize>(result: T) -> Result<T, String> {
    let size = serde_json::to_value(&result).map_or(usize::MAX, |value| php_json_len(&value));
    if size > RESULT_JSON_LIMIT {
        return Err("database.query_failed: the result is larger than a read answers".into());
    }
    Ok(result)
}

/// `database.tables`: the database's table names.
pub fn tables(call: &DatabaseTables) -> Result<TableNames, String> {
    let login = login(&call.login)?;
    let rows = read(&login, Mode::Tables, tables_sql(login.driver))?;
    within_limit(table_names(&records(rows), &cleaner(&login.password)))
}

/// `database.schema`: every table with its columns.
pub fn schema(call: &DatabaseSchema) -> Result<SchemaTables, String> {
    let login = login(&call.login)?;
    let rows = read(&login, Mode::Schema, columns(login.driver))?;
    within_limit(schema_tables(&records(rows), &cleaner(&login.password)))
}

/// `database.query`: one read-only statement; at most 500 rows within the read limits.
pub fn query(call: &DatabaseQuery) -> Result<QueryRows, String> {
    let login = login(&call.login)?;
    let statement = query_statement(login.driver, &call.sql)?;
    let rows = read(&login, Mode::Query, &statement)?;
    let (columns, truncated) = (rows.columns.clone(), rows.truncated);
    let shaped = query_rows(&columns, records(rows), truncated)
        .map_err(|code| format!("{code}: the read answered no result"))?;
    within_limit(redact_rows(shaped, &cleaner(&login.password)))
}

/// Each row as a column name → value record. As PHP's `array_combine`, a repeated column name keeps its last value.
fn records(rows: Rows) -> Vec<Map<String, Value>> {
    let Rows { columns, rows, .. } = rows;
    rows.into_iter()
        .map(|values| {
            columns
                .iter()
                .cloned()
                .zip(
                    values
                        .into_iter()
                        .map(|v| v.map_or(Value::Null, Value::String)),
                )
                .collect()
        })
        .collect()
}

/// A query's rows, within PHP's row count and rows-JSON limits; beyond them the result says `truncated`.
fn query_rows(
    columns: &[String],
    records: Vec<Map<String, Value>>,
    mut truncated: bool,
) -> Result<QueryRows, &'static str> {
    if columns.len() > ROW_LIMIT {
        return Err("database.query_failed");
    }
    let mut kept: Vec<Map<String, Value>> = Vec::new();
    for record in records {
        if kept.len() >= ROW_LIMIT
            || php_json_len(&json!([columns, kept, record])) > ROWS_JSON_LIMIT
        {
            truncated = true;
            break;
        }
        kept.push(record);
    }
    Ok(QueryRows {
        columns: columns.to_vec(),
        row_count: kept.len(),
        rows: kept,
        truncated,
    })
}

fn text(record: &Map<String, Value>, name: &str) -> String {
    record
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// The table names of a `tables` catalog read.
fn table_names(records: &[Map<String, Value>], clean: &impl Fn(&str) -> String) -> TableNames {
    TableNames {
        tables: records
            .iter()
            .map(|record| clean(&text(record, "name")))
            .collect(),
    }
}

/// One catalog row as Orbit's column: PostgreSQL answers `t`/`true`, MySQL answers `1`.
fn column(record: &Map<String, Value>, clean: &impl Fn(&str) -> String) -> Column {
    let truth = |name: &str| {
        matches!(
            record.get(name).and_then(Value::as_str),
            Some("t" | "true" | "1")
        )
    };
    Column {
        name: clean(&text(record, "name")),
        kind: clean(&text(record, "type")),
        nullable: truth("nullable"),
        default: record
            .get("default_value")
            .and_then(Value::as_str)
            .map(clean),
        primary: truth("is_primary"),
    }
}

/// Every table's columns, in the order the catalog answered them.
fn schema_tables(records: &[Map<String, Value>], clean: &impl Fn(&str) -> String) -> SchemaTables {
    let mut tables: Vec<SchemaTable> = Vec::new();
    for record in records {
        let name = clean(&text(record, "table_name"));
        let column = column(record, clean);
        match tables.iter_mut().find(|table| table.name == name) {
            Some(table) => table.columns.push(column),
            None => tables.push(SchemaTable {
                name,
                columns: vec![column],
            }),
        }
    }
    SchemaTables { tables }
}

/// The length of PHP's `json_encode` of the value: serde's JSON, plus PHP's escaped slashes and its `\uXXXX` for every
/// non-ASCII character. Orbit's limits count these bytes.
fn php_json_len(value: &Value) -> usize {
    let encoded = value.to_string();
    let extra: usize = encoded
        .chars()
        .map(|c| match c {
            '/' => 1,
            c if !c.is_ascii() => 6 * c.len_utf16() - c.len_utf8(),
            _ => 0,
        })
        .sum();
    encoded.len() + extra
}

/// Redacts a result's text as Orbit's `families/database/read.rs` does: the connection's password, then
/// [`orbit_redact::redact_text`]. Unlike command output, 64-hex values (such as Sanctum SHA-256 hashes in
/// `personal_access_tokens`) stay intact.
fn cleaner(password: &str) -> impl Fn(&str) -> String + '_ {
    move |text: &str| {
        let text = if password.is_empty() {
            text.to_owned()
        } else {
            text.replace(password, orbit_redact::REDACTED)
        };
        orbit_redact::redact_text(&text)
    }
}

/// A query's rows with every column name, key and text value redacted.
fn redact_rows(rows: QueryRows, clean: &impl Fn(&str) -> String) -> QueryRows {
    QueryRows {
        columns: rows.columns.iter().map(|c| clean(c)).collect(),
        rows: rows
            .rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|(key, value)| {
                        let value = match value {
                            Value::String(text) => Value::String(clean(&text)),
                            other => other,
                        };
                        (clean(&key), value)
                    })
                    .collect()
            })
            .collect(),
        ..rows
    }
}

fn write_error(error: &sqlx::Error) -> String {
    let Some(db) = error.as_database_error() else {
        return "database.write_outcome_unknown: the session ended before the answer".into();
    };
    match (db.try_downcast_ref::<MySqlDatabaseError>(), db.code()) {
        (Some(my), Some(state)) => {
            format!("database.query_failed: ERROR {} ({state})", my.number())
        }
        (Some(my), None) => format!("database.query_failed: ERROR {}", my.number()),
        (None, Some(state)) => format!("database.query_failed: ERROR {state}"),
        (None, None) => "database.query_failed: ERROR".into(),
    }
}

/// Runs one write statement on MySQL via `COM_STMT_PREPARE` (single-statement protocol). When
/// MySQL explicitly rejects `PREPARE` with error 1295 (`ER_UNSUPPORTED_PS`, e.g. `CREATE TABLE`),
/// falls back to the text protocol only after [`strict_single_statement`] confirms no `;` appears
/// anywhere in the statement (ported from Orbit `sql_write.rs:561-594`).
async fn mysql_write_statement(connection: &mut MySqlConnection, sql: &str) -> Result<u64, String> {
    let result = match (&mut *connection)
        .prepare(AssertSqlSafe(sql.to_owned()).into_sql_str())
        .await
    {
        Ok(statement) => statement.query().execute(&mut *connection).await,
        Err(error) if is_mysql_unsupported_prepare(&error) => {
            let text = strict_single_statement(sql)?;
            sqlx::raw_sql(AssertSqlSafe(text.to_owned()))
                .execute(&mut *connection)
                .await
        }
        Err(error) => Err(error),
    };
    result
        .map(|done| done.rows_affected())
        .map_err(|error| write_error(&error))
}

/// The params of a `database.write` order.
#[derive(Deserialize)]
struct WriteInput {
    #[serde(flatten)]
    login: DatabaseLogin,
    sql: String,
}

/// `database.write`: one statement as the connection's login; the result is the affected row count, never rows.
pub fn write(params: &Value) -> Result<Value, String> {
    let input: WriteInput = serde_json::from_value(params.clone()).map_err(|_| {
        "params must hold driver, address, port, database, username, password and sql".to_owned()
    })?;
    let login = login(&input.login)?;
    let sql = sql::validate(login.driver, &input.sql, true).map_err(|r| r.to_string())?;
    let sql = sql.trim_end();
    let sql = sql.strip_suffix(';').unwrap_or(sql).trim_end().to_owned();
    let count = match login.driver {
        Driver::Pgsql => {
            let options = session::pg_options(
                login.address,
                login.port,
                &login.user,
                &login.password,
                &login.database,
                Some(STATEMENT_TIMEOUT),
            );
            session::block_on(async {
                let mut connection = session::pg_connect(&options).await?;
                // Extended protocol Parse enforces a single statement (Orbit `sql_write.rs:228-238`).
                let done = sqlx::query(AssertSqlSafe(sql))
                    .persistent(false)
                    .execute(&mut connection)
                    .await
                    .map(|result| result.rows_affected())
                    .map_err(|error| write_error(&error));
                let _ = connection.close().await;
                done
            })??
        }
        Driver::Mysql => {
            let options = session::my_options(
                login.address,
                login.port,
                &login.user,
                &login.password,
                &login.database,
            )
            .found_rows(false);
            session::block_on(async {
                let mut connection = session::my_connect(&options).await?;
                let setup = sqlx::raw_sql(
                    "SET SESSION innodb_lock_wait_timeout = 25, SESSION lock_wait_timeout = 25, \
                     SESSION max_execution_time = 25000",
                )
                .execute(&mut connection)
                .await
                .map_err(|_| query_failed());
                let done = match setup {
                    Ok(_) => mysql_write_statement(&mut connection, &sql).await,
                    Err(e) => Err(e),
                };
                let _ = connection.close().await;
                done
            })??
        }
        Driver::Redis => unreachable!(),
    };
    Ok(json!({"row_count": count, "truncated": false}))
}

/// Tests: one read by its `mode` (`tables`, `schema` or `query`) from JSON params, as the live database tests write
/// them, answered as JSON.
#[cfg(test)]
pub(crate) fn read_json(params: &Value) -> Result<Value, String> {
    let login: DatabaseLogin =
        serde_json::from_value(params.clone()).map_err(|e| format!("params: {e}"))?;
    let json = |reply: Result<Value, serde_json::Error>| reply.map_err(|e| e.to_string());
    match params["mode"].as_str() {
        Some("tables") => json(serde_json::to_value(tables(&DatabaseTables { login })?)),
        Some("schema") => json(serde_json::to_value(schema(&DatabaseSchema { login })?)),
        Some("query") => json(serde_json::to_value(query(&DatabaseQuery {
            login,
            sql: params["sql"].as_str().unwrap_or_default().to_owned(),
        })?)),
        other => Err(format!("no read mode {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_statement_limit_is_the_shared_limit() {
        assert_eq!(
            STATEMENT_TIMEOUT,
            orbit_proto::database_limits::SQL_STATEMENT
                .as_millis()
                .to_string()
        );
    }

    fn rows(columns: &[&str], rows: Vec<Vec<Option<&str>>>, truncated: bool) -> Rows {
        Rows {
            columns: columns.iter().map(|c| (*c).to_owned()).collect(),
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(|v| v.map(str::to_owned)).collect())
                .collect(),
            truncated,
            bytes: 0,
        }
    }

    fn keep(text: &str) -> String {
        text.to_owned()
    }

    #[test]
    fn a_query_answers_rows_keyed_by_column_with_nulls() {
        let read = rows(
            &["id", "note"],
            vec![vec![Some("1"), None], vec![Some("2"), Some("x")]],
            false,
        );
        let columns = read.columns.clone();
        let result = query_rows(&columns, records(read), false).unwrap();
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            json!({"columns":["id","note"],"rows":[{"id":"1","note":null},{"id":"2","note":"x"}],"row_count":2,"truncated":false})
        );
    }

    #[test]
    fn a_query_keeps_the_servers_truncation_and_cuts_at_the_rows_json_limit() {
        let one = rows(&["v"], vec![vec![Some("a")]], true);
        let truncated = query_rows(&["v".to_owned()], records(one), true).unwrap();
        assert!(truncated.truncated);
        let long = "x".repeat(4_000);
        let three = rows(&["v"], vec![vec![Some(long.as_str())]; 3], false);
        let cut = query_rows(&["v".to_owned()], records(three), false).unwrap();
        assert_eq!((cut.row_count, cut.truncated), (2, true));
        let wide: Vec<String> = (0..=ROW_LIMIT).map(|n| format!("c{n}")).collect();
        assert_eq!(
            query_rows(&wide, Vec::new(), false),
            Err("database.query_failed")
        );
    }

    #[test]
    fn catalog_reads_answer_orbits_shapes() {
        let tables = table_names(
            &records(rows(
                &["name"],
                vec![vec![Some("a")], vec![Some("b")]],
                false,
            )),
            &keep,
        );
        assert_eq!(
            serde_json::to_value(tables).unwrap(),
            json!({"tables":["a","b"]})
        );
        let names = [
            "table_name",
            "name",
            "type",
            "nullable",
            "default_value",
            "is_primary",
        ];
        let catalog = vec![
            vec![
                Some("orders"),
                Some("id"),
                Some("integer"),
                Some("f"),
                None,
                Some("t"),
            ],
            vec![
                Some("orders"),
                Some("note"),
                Some("text"),
                Some("t"),
                Some("'x'::text"),
                Some("f"),
            ],
            vec![
                Some("users"),
                Some("id"),
                Some("bigint"),
                Some("f"),
                None,
                Some("t"),
            ],
        ];
        let schema = schema_tables(&records(rows(&names, catalog, false)), &keep);
        assert_eq!(
            serde_json::to_value(&schema.tables[0]).unwrap(),
            json!({"name":"orders","columns":[
                {"name":"id","type":"integer","nullable":false,"default":null,"primary":true},
                {"name":"note","type":"text","nullable":true,"default":"'x'::text","primary":false}]})
        );
        assert_eq!(schema.tables[1].name, "users");
        assert!(columns(Driver::Mysql).contains("c.TABLE_SCHEMA = DATABASE()"));
    }

    #[test]
    fn the_server_side_limits_mark_truncation() {
        let mut r = Rows::default();
        for _ in 0..ROW_LIMIT {
            assert!(r.push(vec![Some("a".into())]));
        }
        assert!(!r.push(vec![Some("a".into())]));
        assert!(r.truncated);
        let mut big = Rows::default();
        assert!(!big.push(vec![Some("x".repeat(OUTPUT_LIMIT + 1))]));
        assert!(big.truncated);
    }

    #[test]
    fn php_json_length_counts_escaped_slashes_and_unicode() {
        assert_eq!(php_json_len(&json!("a/b")), "\"a\\/b\"".len());
        assert_eq!(php_json_len(&json!("é")), "\"\\u00e9\"".len());
        assert_eq!(php_json_len(&json!("😀")), "\"\\ud83d\\ude00\"".len());
    }

    #[test]
    fn the_password_never_leaves_in_a_result_and_64_hex_tokens_stay() {
        let sanctum_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let read = rows(
            &["pw-123 key", "token", "url"],
            vec![vec![
                Some("it is pw-123 and more"),
                Some(sanctum_hash),
                Some("https://user:pw@host/x"),
            ]],
            false,
        );
        let columns = read.columns.clone();
        let shaped = query_rows(&columns, records(read), false).unwrap();
        let redacted = redact_rows(shaped, &cleaner("pw-123"));
        assert_eq!(
            serde_json::to_value(redacted).unwrap(),
            json!({"columns":["[REDACTED] key","token","url"],"row_count":1,"truncated":false,"rows":[
                {"[REDACTED] key":"it is [REDACTED] and more","token":sanctum_hash,"url":"https://[REDACTED]@host/x"}]})
        );
        let schema = schema_tables(
            &records(rows(
                &["table_name", "name", "type", "default_value"],
                vec![vec![
                    Some("t"),
                    Some("c"),
                    Some("text"),
                    Some("'pw-123'::text"),
                ]],
                false,
            )),
            &cleaner("pw-123"),
        );
        assert_eq!(
            schema.tables[0].columns[0].default.as_deref(),
            Some("'[REDACTED]'::text")
        );
    }

    fn base() -> Value {
        json!({"driver": "pgsql", "address": "10.0.0.5", "port": 5432, "database": "shop", "username": "shop", "password": "pw"})
    }

    fn typed(value: Value) -> DatabaseLogin {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_query_follows_the_read_rules() {
        assert_eq!(
            query_statement(Driver::Pgsql, "SELECT 1;").unwrap(),
            "SELECT 1"
        );
        assert_eq!(tables_sql(Driver::Pgsql), PG_TABLES);
        assert_eq!(tables_sql(Driver::Mysql), MY_TABLES);
        assert_eq!(
            query_statement(Driver::Pgsql, "DELETE FROM orders").unwrap_err(),
            "database.write_required: Write SQL requires the write flag."
        );
        assert_eq!(
            query_statement(Driver::Pgsql, "SELECT lo_unlink(1)").unwrap_err(),
            "database.query_refused: The read calls a statement, verb or function that a read may not use."
        );
    }

    #[test]
    fn logins_are_checked_and_never_admin() {
        assert!(login(&typed(base())).is_ok());
        let mut p = base();
        p["username"] = json!("postgres");
        assert!(login(&typed(p)).is_err());
        let mut my = base();
        my["driver"] = json!("mysql");
        my["port"] = json!(3306);
        assert!(login(&typed(my.clone())).is_ok());
        my["username"] = json!("root");
        assert!(login(&typed(my)).is_err());
        let mut p = base();
        p["password"] = json!("");
        assert!(login(&typed(p)).is_err());
        let mut p = base();
        p["database"] = json!("a;b");
        assert!(login(&typed(p)).is_err());
        let mut p = base();
        p["port"] = json!(0);
        assert!(login(&typed(p)).is_err());
        // The server never publishes on loopback or a public address.
        for address in ["127.0.0.1", "8.8.8.8", "x"] {
            let mut p = base();
            p["address"] = json!(address);
            assert!(login(&typed(p)).is_err());
        }
        // A Valkey connection is no SQL login.
        let mut vk = base();
        vk["driver"] = json!("redis");
        assert!(serde_json::from_value::<DatabaseLogin>(vk).is_err());
    }

    #[test]
    fn a_write_refuses_more_than_one_statement_before_it_logs_in() {
        let mut p = base();
        p["sql"] = json!("UPDATE t SET a = 1; DROP TABLE t");
        assert_eq!(
            write(&p).unwrap_err(),
            "database.sql_multiple_statements: Database inspection accepts one SQL statement."
        );
        // MySQL executable comment & backslash-escape stacking refused before login.
        let mut my = base();
        my["driver"] = json!("mysql");
        my["port"] = json!(3306);
        for stacked in [
            "INSERT INTO t VALUES (1) /*! ; DROP TABLE t */",
            r"INSERT INTO t VALUES ('a\''); DROP TABLE t",
        ] {
            my["sql"] = json!(stacked);
            assert_eq!(
                write(&my).unwrap_err(),
                "database.sql_multiple_statements: Database inspection accepts one SQL statement.",
                "{stacked}"
            );
        }
    }

    #[test]
    fn strict_single_statement_strips_one_trailing_semicolon_and_forbids_any_other() {
        assert_eq!(strict_single_statement("SHOW TABLES"), Ok("SHOW TABLES"));
        assert_eq!(strict_single_statement("SHOW TABLES;  "), Ok("SHOW TABLES"));
        assert!(strict_single_statement("SHOW TABLES;;").is_err());
        assert!(strict_single_statement("CREATE TABLE t (a TEXT DEFAULT 'x;y')").is_err());
        assert!(strict_single_statement("SHOW TABLES /*! ; DROP TABLE t */").is_err());
    }
}
