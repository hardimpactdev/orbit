//! `database.read` and `database.write`: one bounded statement as the connection's own login, through sqlx.
//!
//! Ported from the old Orbit agent's `sql_read.rs` (the session, the catalog queries and the row limits) and the old
//! Rust Gateway's `families/database/read.rs` (`shape`: PHP's result for each mode, its JSON limits and the password
//! redaction), both on `feat/gateway-rust-migration`, for PostgreSQL. The SQL checks are in [`super::sql`].
//!
//! A read runs inside a READ ONLY transaction with a statement limit and is rolled back. Values come back as the
//! server's text (the simple query protocol); SQL NULL stays null. A write runs the one statement and answers only the
//! affected row count.

use futures::TryStreamExt as _;
use serde_json::{Map, Value, json};
use sqlx::postgres::{PgConnection, PgRow};
use sqlx::{
    AssertSqlSafe, Column as _, Connection as _, Executor as _, Row as _, SqlSafeStr as _,
    Statement as _, ValueRef as _,
};
use zeroize::Zeroize as _;

use super::super::Context;
use super::{session, sql, valid_name};

/// The most rows one read takes from the server; one more marks it truncated.
const ROW_LIMIT: usize = 500;
/// The most bytes of values one read takes from the server.
const OUTPUT_LIMIT: usize = 65_536;
/// PHP's limits on what a read answers (DatabaseRead): the rows' JSON and the whole result's JSON.
const ROWS_JSON_LIMIT: usize = 11_000;
const RESULT_JSON_LIMIT: usize = 15_000;
/// The longest table name `describe` takes.
const TABLE_MAX: usize = 64;
/// The server's statement limit, in milliseconds: below the Gateway's 30-second action timeout.
const STATEMENT_TIMEOUT: &str = "25000";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Query,
    Tables,
    Schema,
    Describe,
}

/// The login an action uses: the server's address and the connection's database, user and password.
struct Login {
    address: std::net::Ipv4Addr,
    database: String,
    user: String,
    password: String,
}

impl Drop for Login {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

fn login(params: &Value) -> Result<Login, String> {
    let text = |key: &str| {
        params[key]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("params.{key} is required"))
    };
    let login = Login {
        address: session::address(params)?,
        database: text("database")?,
        user: text("username")?,
        password: text("password")?,
    };
    if !valid_name(&login.database) {
        return Err("params.database is not a valid name".into());
    }
    if !valid_name(&login.user) || login.user == "postgres" {
        return Err("params.username is not a valid login".into());
    }
    if !session::valid_password(&login.password) {
        return Err("params.password must be one line of at most 1024 bytes".into());
    }
    Ok(login)
}

/// A letter or underscore, then letters, digits or underscores, at most [`TABLE_MAX`] bytes: Orbit's table rule.
fn table_name(table: &str) -> bool {
    (1..=TABLE_MAX).contains(&table.len())
        && table
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && table
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

const TABLES: &str = "SELECT tablename AS name FROM pg_catalog.pg_tables WHERE schemaname = current_schema() ORDER BY tablename";

/// One catalog query for one table (describe) or every table (schema), in column order.
fn columns(table: Option<&str>) -> String {
    format!(
        "SELECT c.relname AS table_name, a.attname AS name, pg_catalog.format_type(a.atttypid, a.atttypmod) AS type, \
         NOT a.attnotnull AS nullable, pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) AS default_value, \
         COALESCE(i.indisprimary, false) AS is_primary FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c \
         ON c.oid = a.attrelid AND c.relkind IN ('r', 'p') AND c.relnamespace = pg_catalog.to_regnamespace(current_schema()) \
         LEFT JOIN pg_catalog.pg_attrdef ad ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum \
         LEFT JOIN pg_catalog.pg_index i ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) AND i.indisprimary \
         WHERE a.attnum > 0 AND NOT a.attisdropped{} ORDER BY c.relname, a.attnum",
        table.map_or_else(String::new, |table| format!(" AND c.relname = '{table}'"))
    )
}

/// The mode, the statement it runs and, for describe, its table.
fn statement(params: &Value) -> Result<(Mode, String, String), String> {
    let mode = match params["mode"].as_str() {
        Some("query") => Mode::Query,
        Some("tables") => Mode::Tables,
        Some("schema") => Mode::Schema,
        Some("describe") => Mode::Describe,
        _ => return Err("params.mode must be query, tables, schema or describe".into()),
    };
    let sql = params["sql"].as_str();
    let table = params["table"].as_str();
    match mode {
        Mode::Query => {
            if table.is_some() {
                return Err("a query takes no table".into());
            }
            let sql = sql::validate(sql.unwrap_or_default(), false).map_err(|r| r.to_string())?;
            let sql = sql.trim_end_matches(';').trim_end();
            Ok((mode, sql.to_owned(), String::new()))
        }
        Mode::Tables | Mode::Schema if sql.is_some() || table.is_some() => {
            Err("a catalog read takes no SQL or table".into())
        }
        Mode::Tables => Ok((mode, TABLES.to_owned(), String::new())),
        Mode::Schema => Ok((mode, columns(None), String::new())),
        Mode::Describe => {
            let table = table
                .filter(|table| table_name(table))
                .ok_or("params.table is not one identifier")?;
            if sql.is_some() {
                return Err("a catalog read takes no SQL".into());
            }
            Ok((mode, columns(Some(table)), table.to_owned()))
        }
    }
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

async fn read_rows(connection: &mut PgConnection, statement: &str) -> Result<Rows, String> {
    execute(connection, "BEGIN READ ONLY").await?;
    let mut rows = Rows::default();
    {
        let mut stream = sqlx::raw_sql(AssertSqlSafe(statement.to_owned())).fetch(&mut *connection);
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
        // An empty result still names its columns: describe the statement without running it. A statement the
        // server cannot prepare (SHOW, for one) keeps none.
        if let Ok(prepared) = (&mut *connection)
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
    execute(connection, "ROLLBACK").await?;
    Ok(rows)
}

pub fn read(ctx: &Context, params: &Value) -> Result<Value, String> {
    let login = login(params)?;
    let (mode, statement, table) = statement(params)?;
    let options = session::options(
        ctx,
        login.address,
        &login.user,
        &login.password,
        &login.database,
        Some(STATEMENT_TIMEOUT),
    );
    let rows = session::block_on(async {
        let mut connection = session::connect(&options).await?;
        let rows = read_rows(&mut connection, &statement).await;
        let _ = connection.close().await;
        rows
    })??;
    let result =
        shape(mode, &table, rows).map_err(|code| format!("{code}: the read answered no result"))?;
    let result = redact(result, &login.password);
    if php_json_len(&result) > RESULT_JSON_LIMIT {
        return Err("database.query_failed: the result is larger than a read answers".into());
    }
    Ok(result)
}

/// The rows as Orbit's result: rows for a query, names for tables, columns for describe and schema.
fn shape(mode: Mode, table: &str, rows: Rows) -> Result<Value, &'static str> {
    let Rows {
        columns,
        rows,
        truncated,
        ..
    } = rows;
    let records: Vec<Map<String, Value>> = rows
        .into_iter()
        .map(|values| {
            // As PHP's array_combine: a repeated column name keeps its last value.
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
        .collect();
    Ok(match mode {
        Mode::Query => query_rows(&columns, records, truncated)?,
        Mode::Tables => {
            json!({"tables": records.iter().map(|record| text(record, "name")).collect::<Vec<_>>()})
        }
        Mode::Describe if records.is_empty() => return Err("database.table_missing"),
        Mode::Describe => {
            json!({"table": table, "columns": records.iter().map(column).collect::<Vec<_>>()})
        }
        Mode::Schema => json!({"tables": schema(&records)}),
    })
}

/// A query's rows, within PHP's row count and rows-JSON limits; beyond them the result says `truncated`.
fn query_rows(
    columns: &[String],
    records: Vec<Map<String, Value>>,
    mut truncated: bool,
) -> Result<Value, &'static str> {
    if columns.len() > ROW_LIMIT {
        return Err("database.query_failed");
    }
    let mut kept: Vec<Value> = Vec::new();
    for record in records {
        let record = Value::Object(record);
        if kept.len() >= ROW_LIMIT
            || php_json_len(&json!([columns, kept, record])) > ROWS_JSON_LIMIT
        {
            truncated = true;
            break;
        }
        kept.push(record);
    }
    Ok(json!({"columns": columns, "row_count": kept.len(), "rows": kept, "truncated": truncated}))
}

fn text(record: &Map<String, Value>, name: &str) -> String {
    record
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// One catalog row as Orbit's column: PostgreSQL answers `t` for true.
fn column(record: &Map<String, Value>) -> Value {
    let truth = |name: &str| matches!(record.get(name).and_then(Value::as_str), Some("t" | "true"));
    json!({"name": text(record, "name"), "type": text(record, "type"), "nullable": truth("nullable"),
        "default": record.get("default_value").cloned().unwrap_or(Value::Null), "primary": truth("is_primary")})
}

/// Every table's columns, in the order the catalog answered them.
fn schema(records: &[Map<String, Value>]) -> Vec<Value> {
    let mut tables: Vec<(String, Vec<Value>)> = Vec::new();
    for record in records {
        let name = text(record, "table_name");
        match tables.iter_mut().find(|(table, _)| *table == name) {
            Some((_, columns)) => columns.push(column(record)),
            None => tables.push((name, vec![column(record)])),
        }
    }
    tables
        .into_iter()
        .map(|(name, columns)| json!({"name": name, "columns": columns}))
        .collect()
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

/// Redacts a result as Orbit's `families/database/read.rs` does: the connection's password, then
/// [`orbit_redact::redact_text`], in every key and string. Unlike command output, 64-hex values
/// (such as Sanctum SHA-256 hashes in `personal_access_tokens`) stay intact.
fn redact(value: Value, password: &str) -> Value {
    let clean = |text: &str| {
        let text = if password.is_empty() {
            text.to_owned()
        } else {
            text.replace(password, orbit_redact::REDACTED)
        };
        orbit_redact::redact_text(&text)
    };
    match value {
        Value::String(text) => Value::String(clean(&text)),
        Value::Array(values) => {
            Value::Array(values.into_iter().map(|v| redact(v, password)).collect())
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (clean(&key), redact(value, password)))
                .collect(),
        ),
        other => other,
    }
}

/// `database.write`: one statement as the connection's login; the result is the affected row count, never rows.
pub fn write(ctx: &Context, params: &Value) -> Result<Value, String> {
    let login = login(params)?;
    let sql = sql::validate(params["sql"].as_str().unwrap_or_default(), true)
        .map_err(|r| r.to_string())?;
    let sql = sql.trim_end_matches(';').trim_end().to_owned();
    let options = session::options(
        ctx,
        login.address,
        &login.user,
        &login.password,
        &login.database,
        Some(STATEMENT_TIMEOUT),
    );
    let count = session::block_on(async {
        let mut connection = session::connect(&options).await?;
        let done = sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(&mut connection)
            .await
            .map(|result| result.rows_affected())
            .map_err(
                |error| match error.as_database_error().and_then(|e| e.code()) {
                    Some(state) => format!("database.query_failed: ERROR {state}"),
                    None => {
                        "database.write_outcome_unknown: the session ended before the answer".into()
                    }
                },
            );
        let _ = connection.close().await;
        done
    })??;
    Ok(json!({"row_count": count, "truncated": false}))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn a_query_answers_rows_keyed_by_column_with_nulls() {
        let result = shape(
            Mode::Query,
            "",
            rows(
                &["id", "note"],
                vec![vec![Some("1"), None], vec![Some("2"), Some("x")]],
                false,
            ),
        )
        .unwrap();
        assert_eq!(
            result,
            json!({"columns":["id","note"],"rows":[{"id":"1","note":null},{"id":"2","note":"x"}],"row_count":2,"truncated":false})
        );
    }

    #[test]
    fn a_query_keeps_the_servers_truncation_and_cuts_at_the_rows_json_limit() {
        let truncated = shape(Mode::Query, "", rows(&["v"], vec![vec![Some("a")]], true)).unwrap();
        assert_eq!(truncated["truncated"], true);
        let long = "x".repeat(4_000);
        let three = vec![vec![Some(long.as_str())]; 3];
        let cut = shape(Mode::Query, "", rows(&["v"], three, false)).unwrap();
        assert_eq!(
            (cut["row_count"].as_u64(), cut["truncated"].as_bool()),
            (Some(2), Some(true))
        );
    }

    #[test]
    fn catalog_modes_answer_orbits_shapes() {
        let tables = shape(
            Mode::Tables,
            "",
            rows(&["name"], vec![vec![Some("a")], vec![Some("b")]], false),
        )
        .unwrap();
        assert_eq!(tables, json!({"tables":["a","b"]}));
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
        let describe = shape(
            Mode::Describe,
            "orders",
            rows(&names, catalog[..2].to_vec(), false),
        )
        .unwrap();
        assert_eq!(
            describe,
            json!({"table":"orders","columns":[
                {"name":"id","type":"integer","nullable":false,"default":null,"primary":true},
                {"name":"note","type":"text","nullable":true,"default":"'x'::text","primary":false}]})
        );
        let schema = shape(Mode::Schema, "", rows(&names, catalog, false)).unwrap();
        assert_eq!(schema["tables"][1]["name"], "users");
        assert_eq!(
            shape(Mode::Describe, "gone", rows(&names, vec![], false)),
            Err("database.table_missing")
        );
        let wide: Vec<String> = (0..=ROW_LIMIT).map(|n| format!("c{n}")).collect();
        let wide: Vec<&str> = wide.iter().map(String::as_str).collect();
        assert_eq!(
            shape(Mode::Query, "", rows(&wide, vec![], false)),
            Err("database.query_failed")
        );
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
    fn the_password_never_leaves_in_a_result() {
        assert_eq!(
            redact(
                json!({"rows":[{"pw-123 key":"it is pw-123 and more","url":"https://user:pw@host/x"}]}),
                "pw-123"
            ),
            json!({"rows":[{"[REDACTED] key":"it is [REDACTED] and more","url":"https://[REDACTED]@host/x"}]})
        );
    }

    #[test]
    fn database_read_keeps_64_hex_tokens_intact_through_finalize() {
        let sanctum_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let shaped = shape(
            Mode::Query,
            "",
            rows(
                &["token", "note"],
                vec![vec![
                    Some(sanctum_hash),
                    Some("pw-123 https://u:p@example.com/db"),
                ]],
                false,
            ),
        )
        .unwrap();
        let redacted = redact(shaped, "pw-123");
        let finalized = crate::executor::finalize(
            uuid::Uuid::new_v4(),
            orbit_proto::action::DATABASE_READ,
            Ok(redacted),
        );
        assert!(finalized.ok);
        assert_eq!(finalized.output["rows"][0]["token"], sanctum_hash);
        assert_eq!(
            finalized.output["rows"][0]["note"],
            "[REDACTED] https://[REDACTED]@example.com/db"
        );
    }

    fn base() -> Value {
        json!({"address": "10.0.0.5", "database": "shop", "username": "shop", "password": "pw"})
    }

    #[test]
    fn statements_follow_the_mode() {
        let with = |extra: Value| {
            let mut p = base();
            p.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            statement(&p)
        };
        assert_eq!(
            with(json!({"mode": "query", "sql": "SELECT 1;"}))
                .unwrap()
                .1,
            "SELECT 1"
        );
        assert_eq!(with(json!({"mode": "tables"})).unwrap().1, TABLES);
        assert!(
            with(json!({"mode": "describe", "table": "orders"}))
                .unwrap()
                .1
                .contains("c.relname = 'orders'")
        );
        assert!(with(json!({"mode": "describe", "table": "o'rders"})).is_err());
        assert!(with(json!({"mode": "tables", "sql": "SELECT 1"})).is_err());
        assert!(with(json!({"mode": "other"})).is_err());
        assert_eq!(
            with(json!({"mode": "query", "sql": "DELETE FROM orders"})).unwrap_err(),
            "database.write_required: Write SQL requires the write flag."
        );
        assert_eq!(
            with(json!({"mode": "query", "sql": "SELECT lo_unlink(1)"})).unwrap_err(),
            "database.query_refused: The read calls a statement, verb or function that a read may not use."
        );
    }

    #[test]
    fn logins_are_checked_and_never_postgres() {
        assert!(login(&base()).is_ok());
        let mut p = base();
        p["username"] = json!("postgres");
        assert!(login(&p).is_err());
        let mut p = base();
        p["password"] = json!("");
        assert!(login(&p).is_err());
        let mut p = base();
        p["database"] = json!("a;b");
        assert!(login(&p).is_err());
        // The server never publishes on loopback or a public address.
        for address in [
            json!(null),
            json!("127.0.0.1"),
            json!("8.8.8.8"),
            json!("x"),
        ] {
            let mut p = base();
            p["address"] = address;
            assert!(login(&p).is_err());
        }
    }

    #[test]
    fn a_write_refuses_more_than_one_statement_before_it_logs_in() {
        let ctx = crate::executor::tests::ctx();
        let mut p = base();
        p["sql"] = json!("UPDATE t SET a = 1; DROP TABLE t");
        assert_eq!(
            write(&ctx, &p).unwrap_err(),
            "database.sql_multiple_statements: Database inspection accepts one SQL statement."
        );
    }
}
