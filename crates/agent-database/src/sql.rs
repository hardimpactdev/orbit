//! The checks a caller's SQL passes before `database.read` or `database.write` runs it, in Orbit's
//! order (`DatabaseRead::assertReadable` in PHP; `sql_validation.rs` and `public_sql.rs::validate_sql`
//! in Orbit).
//!
//! Reads also run inside a `READ ONLY` transaction and enforce single-statement execution at the
//! protocol level (PostgreSQL extended protocol / MySQL `PREPARE` with a strict `;` ban on
//! `ER_UNSUPPORTED_PS`), and writes enforce the same protocol-level single-statement guarantee.

use std::sync::LazyLock;

use regex::Regex;

use crate::server::Driver;

/// The longest statement a read or write takes.
pub const SQL_MAX: usize = 16_384;

const FUNCTIONS: &str = "abs acos asin atan atan2 avg bit_length cast ceil ceiling char_length character_length coalesce concat concat_ws convert cos count current_date current_time current_timestamp database date date_format date_part date_trunc datediff day decode dense_rank encode exp extract first_value floor format greatest group_concat hex initcap instr json_array json_array_length json_arrayagg json_build_array json_build_object json_extract json_object json_objectagg json_query json_type json_unquote json_value json_agg jsonb_agg jsonb_array_length jsonb_build_array jsonb_build_object jsonb_typeof lag last_value lead least left length ln locate log log10 lower lpad ltrim max md5 min mod month now ntile nullif octet_length percentile_cont percentile_disc position power rand random rank regexp_replace replace reverse right round row_number rpad rtrim sha1 sha2 sign sin split_part sqrt stddev stddev_pop stddev_samp string_agg substr substring sum tan timestampdiff to_char to_date to_timestamp translate trim trunc truncate unhex unix_timestamp upper user variance var_pop var_samp version year array_agg generate_series pg_column_size pg_database_size pg_indexes_size pg_relation_size pg_size_pretty pg_table_size pg_total_relation_size pg_typeof";
const WRITES: &str = "into insert update delete create alter drop truncate grant revoke copy call do execute set commit rollback begin start lock unlock";

const WRITE_VERBS: &[&str] = &[
    "ALTER",
    "ANALYZE",
    "ATTACH",
    "BEGIN",
    "CALL",
    "COMMENT",
    "COMMIT",
    "COPY",
    "CREATE",
    "DELETE",
    "DETACH",
    "DO",
    "DROP",
    "GRANT",
    "INSERT",
    "LOAD",
    "LOCK",
    "MERGE",
    "REINDEX",
    "REPLACE",
    "REVOKE",
    "ROLLBACK",
    "SAVEPOINT",
    "TRUNCATE",
    "UNLOCK",
    "UPDATE",
    "VACUUM",
];

/// Why a statement is refused, as Orbit's error code and message.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused {
    pub code: &'static str,
    pub message: &'static str,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

fn trim(sql: &str) -> &str {
    sql.trim_matches([' ', '\t', '\n', '\r', '\0', '\x0b'])
}

/// Checks a caller's SQL in Orbit's order and answers it trimmed: present, NUL-free, at most
/// [`SQL_MAX`] bytes, one statement, a write only with `write`, and a read only with the read
/// verbs and functions.
pub fn validate(driver: Driver, sql: &str, write: bool) -> Result<&str, Refused> {
    let sql = trim(sql);
    if sql.is_empty() || sql.len() > SQL_MAX || sql.contains('\0') {
        return Err(Refused {
            code: "validation.failed",
            message: "SQL statement is required and must be at most 16384 characters.",
        });
    }
    let (multiple, mutating) = classify(driver, sql);
    if multiple {
        return Err(Refused {
            code: "database.sql_multiple_statements",
            message: "Database inspection accepts one SQL statement.",
        });
    }
    if mutating && !write {
        return Err(Refused {
            code: "database.write_required",
            message: "Write SQL requires the write flag.",
        });
    }
    if !write && !readable(driver, sql) {
        return Err(Refused {
            code: "database.query_refused",
            message: "The read calls a statement, verb or function that a read may not use.",
        });
    }
    Ok(sql)
}

/// Matches a PostgreSQL dollar-quote delimiter `$tag$` starting at `bytes[start] == b'$'`.
/// Returns the end index (exclusive) of the opening delimiter.
fn pg_dollar_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let mut i = start + 1;
    if bytes.get(i) == Some(&b'$') {
        return Some(i + 1);
    }
    if !bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
    {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'$' {
            return Some(i + 1);
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        i += 1;
    }
    None
}

/// Quote- and dialect-aware scan: separates real statement text (with string literals and
/// non-executable comments replaced by spaces) and detects any non-trailing `;` outside quotes.
///
/// - Tracks single/double quotes (and backticks on MySQL, dollar-quotes on PostgreSQL) BEFORE
///   recognizing comments, so strings like `'a--b'` or `'a/*b'` are never corrupted.
/// - Handles backslash escapes inside strings on MySQL (and `E'...'` on PostgreSQL).
/// - Scans inside MySQL executable comments (`/*! ... */` and `/*!50000 ... */`) instead of
///   stripping them, so stacked statements hidden inside executable comments are detected.
/// - Handles nested `/* /* */ */` block comments on PostgreSQL and `#` line comments on MySQL.
fn classify(driver: Driver, sql: &str) -> (bool, bool) {
    static CTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:INSERT|UPDATE|DELETE|REPLACE|CREATE|DROP|ALTER|TRUNCATE|GRANT|REVOKE)\b",
        )
        .expect("static SQL mutation pattern is valid")
    });

    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut stripped = String::with_capacity(len);
    let mut seen_semicolon = false;
    let mut multiple = false;
    let mut in_mysql_exec_comment = false;
    let mut prev_ident_byte = false;

    while i < len {
        let b = bytes[i];

        // End of MySQL executable comment (`*/`) when scanning inside `/*!...*/`.
        if in_mysql_exec_comment && b == b'*' && bytes.get(i + 1) == Some(&b'/') {
            in_mysql_exec_comment = false;
            stripped.push(' ');
            prev_ident_byte = false;
            i += 2;
            continue;
        }

        // Line comment `-- ...`
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            stripped.push(' ');
            prev_ident_byte = false;
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // MySQL `#` line comment
        if driver == Driver::Mysql && b == b'#' {
            stripped.push(' ');
            prev_ident_byte = false;
            i += 1;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment `/* ... */`
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            if driver == Driver::Mysql && bytes.get(i + 2) == Some(&b'!') {
                // MySQL executable comment: `/*!` or `/*!50000` — skip the opener & version digits
                // and keep scanning the executable SQL inside.
                in_mysql_exec_comment = true;
                stripped.push(' ');
                prev_ident_byte = false;
                i += 3;
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                continue;
            }
            stripped.push(' ');
            prev_ident_byte = false;
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if driver == Driver::Pgsql && bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // PostgreSQL C-style escape string `E'...'` / `e'...'`
        if driver == Driver::Pgsql
            && !prev_ident_byte
            && matches!(b, b'E' | b'e')
            && bytes.get(i + 1) == Some(&b'\'')
        {
            if seen_semicolon {
                multiple = true;
            }
            stripped.push(' ');
            prev_ident_byte = false;
            i += 2;
            while i < len {
                match bytes[i] {
                    b'\\' => i = (i + 2).min(len),
                    b'\'' if bytes.get(i + 1) == Some(&b'\'') => i += 2,
                    b'\'' => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
            continue;
        }

        // Single-quoted string `'...'`
        if b == b'\'' {
            if seen_semicolon {
                multiple = true;
            }
            stripped.push(' ');
            prev_ident_byte = false;
            i += 1;
            while i < len {
                match bytes[i] {
                    b'\\' if driver == Driver::Mysql => i = (i + 2).min(len),
                    b'\'' if bytes.get(i + 1) == Some(&b'\'') => i += 2,
                    b'\'' => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
            continue;
        }

        // Double-quoted identifier (PG) or string/identifier (MySQL) `"..."`
        if b == b'"' {
            if seen_semicolon {
                multiple = true;
            }
            stripped.push(' ');
            prev_ident_byte = false;
            i += 1;
            while i < len {
                match bytes[i] {
                    b'\\' if driver == Driver::Mysql => i = (i + 2).min(len),
                    b'"' if bytes.get(i + 1) == Some(&b'"') => i += 2,
                    b'"' => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
            continue;
        }

        // MySQL backtick-quoted identifier `` `...` ``
        if driver == Driver::Mysql && b == b'`' {
            if seen_semicolon {
                multiple = true;
            }
            stripped.push(' ');
            prev_ident_byte = false;
            i += 1;
            while i < len {
                if bytes[i] == b'`' {
                    if bytes.get(i + 1) == Some(&b'`') {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }

        // PostgreSQL dollar-quoted string `$tag$...$tag$`
        if driver == Driver::Pgsql
            && b == b'$'
            && let Some(tag_end) = pg_dollar_tag_end(bytes, i)
        {
            if seen_semicolon {
                multiple = true;
            }
            stripped.push(' ');
            prev_ident_byte = false;
            let tag = &bytes[i..tag_end];
            i = tag_end;
            while i < len {
                if bytes[i..].starts_with(tag) {
                    i += tag.len();
                    break;
                }
                i += 1;
            }
            continue;
        }

        // Statement separator outside quotes and comments
        if b == b';' {
            if seen_semicolon {
                multiple = true;
            }
            seen_semicolon = true;
            stripped.push(' ');
            prev_ident_byte = false;
            i += 1;
            continue;
        }

        if b.is_ascii_whitespace() {
            stripped.push(' ');
            prev_ident_byte = false;
            i += 1;
            continue;
        }

        if seen_semicolon {
            multiple = true;
        }
        // Advance one UTF-8 char cleanly.
        let ch = sql[i..].chars().next().expect("valid UTF-8 offset");
        stripped.push(ch);
        prev_ident_byte = ch.is_ascii_alphanumeric() || ch == '_';
        i += ch.len_utf8();
    }

    let text = stripped.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let verb: String = text.chars().take_while(char::is_ascii_alphabetic).collect();
    let write = match verb.to_ascii_uppercase().as_str() {
        "" => true,
        "WITH" => CTE.is_match(text),
        verb => WRITE_VERBS.contains(&verb),
    };
    (multiple, write)
}

/// Orbit's read allowlist: a read starts with a read verb, names no write word outside quotes,
/// calls only listed functions (or `pg_catalog.` ones on PostgreSQL), holds no comment, backslash,
/// NUL, `$` or PostgreSQL Unicode escape and ends at its only semicolon. Any token right before `(`
/// that is not punctuation counts as a call, quoted names and literals included.
fn readable(driver: Driver, sql: &str) -> bool {
    if sql.contains(['\\', '\0']) {
        return false;
    }
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)'(?:''|[^'])*'|"(?:""|[^"])*"|`(?:``|[^`])*`|--[^\n]*|#[^\n]*|/\*[\s\S]*?\*/|[a-z_][a-z0-9_$]*|[^\s]"#).expect("static MySQL token pattern is valid")
    });
    let raw: Vec<&str> = TOKEN.find_iter(sql).map(|token| token.as_str()).collect();
    if raw
        .iter()
        .any(|token| token.starts_with("--") || token.starts_with('#') || token.starts_with("/*"))
    {
        return false;
    }
    let tokens: Vec<String> = raw
        .iter()
        .map(|token| {
            if token.starts_with('\'') {
                "<literal>".to_owned()
            } else if token.starts_with(['"', '`']) {
                let end = token.len().saturating_sub(1).max(1);
                let name = token
                    .get(1..end)
                    .unwrap_or_default()
                    .replace("\"\"", "\"")
                    .replace("``", "`");
                // A quoted PostgreSQL name keeps its case: `"COUNT"` is not `count`.
                if driver == Driver::Pgsql && token.starts_with('"') {
                    name
                } else {
                    name.to_ascii_lowercase()
                }
            } else {
                token.to_ascii_lowercase()
            }
        })
        .collect();
    if !tokens.first().is_some_and(|word| {
        ["select", "with", "show", "explain", "describe"].contains(&word.as_str())
    }) {
        return false;
    }
    tokens.iter().enumerate().all(|(index, word)| {
        let word = word.as_str();
        if word == "$"
            || (word == ";" && index + 1 != tokens.len())
            || (WRITES.split_ascii_whitespace().any(|v| v == word)
                && !raw[index].starts_with(['"', '`']))
        {
            return false;
        }
        let at = |i| tokens.get(i).map(String::as_str);
        if driver == Driver::Pgsql && pg_unicode_escape(&raw, index) {
            return false;
        }
        if at(index + 1) != Some("(") || punctuation(raw[index]) {
            return true;
        }
        // Whatever stands right before `(` is a call unless it is punctuation: a quoted name, a
        // literal (`U&"f" UESCAPE '!' (`) or a word must all name an allowed function or keyword.
        if raw[index].starts_with('\'') {
            return false;
        }
        let allowed = FUNCTIONS.split_ascii_whitespace().any(|v| v == word)
            || ["as", "in", "exists", "over", "filter", "select", "values"].contains(&word);
        allowed
            && (index == 0
                || at(index - 1) != Some(".")
                || (driver == Driver::Pgsql && index >= 2 && at(index - 2) == Some("pg_catalog")))
    })
}

/// A single ASCII punctuation token, such as `(`, `,` or `=`: never a function name.
fn punctuation(token: &str) -> bool {
    token.len() == 1
        && token
            .bytes()
            .all(|b| b.is_ascii_punctuation() && !matches!(b, b'_' | b'$' | b'"' | b'\'' | b'`'))
}

/// PostgreSQL's Unicode escapes (`U&"…"`, `U&'…'` and `UESCAPE`) spell a name the allowlist cannot
/// read, so a read refuses them.
fn pg_unicode_escape(raw: &[&str], index: usize) -> bool {
    raw[index].eq_ignore_ascii_case("uescape")
        || (raw[index].eq_ignore_ascii_case("u")
            && raw.get(index + 1) == Some(&"&")
            && raw
                .get(index + 2)
                .is_some_and(|next| next.starts_with(['"', '\''])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_statement_boundaries_and_write_classes() {
        assert_eq!(
            classify(Driver::Pgsql, " -- heading\nSELECT 'a;b';"),
            (false, false)
        );
        assert_eq!(classify(Driver::Pgsql, "SELECT 1; SELECT 2"), (true, false));
        assert_eq!(
            classify(
                Driver::Pgsql,
                "WITH data AS (DELETE FROM sample RETURNING id) SELECT id FROM data"
            ),
            (false, true)
        );
        assert_eq!(classify(Driver::Pgsql, "UPDATE t SET a = 1"), (false, true));
    }

    #[test]
    fn classify_preserves_quotes_and_blocks_stacked_escapes_and_executable_comments() {
        // Valid writes containing comment markers and semicolons inside quotes must pass.
        for driver in [Driver::Pgsql, Driver::Mysql] {
            assert_eq!(
                validate(driver, "INSERT INTO t VALUES ('a--b', 'c;d')", true),
                Ok("INSERT INTO t VALUES ('a--b', 'c;d')"),
                "driver {driver:?}"
            );
            assert_eq!(
                validate(driver, "INSERT INTO t VALUES ('a/*b', 'c;d*/')", true),
                Ok("INSERT INTO t VALUES ('a/*b', 'c;d*/')"),
                "driver {driver:?}"
            );
            assert_eq!(
                validate(
                    driver,
                    "UPDATE t SET x = 'one--two;three' WHERE id = 1;",
                    true
                ),
                Ok("UPDATE t SET x = 'one--two;three' WHERE id = 1;"),
                "driver {driver:?}"
            );
        }

        // MySQL executable comments hiding stacked statements must be refused.
        for stacked in [
            "INSERT INTO t VALUES (1) /*! ; DROP TABLE t */",
            "INSERT INTO t VALUES (1) /*!50000 ; DROP TABLE t */",
            r"INSERT INTO t VALUES ('a\''); DROP TABLE t",
            "INSERT INTO t VALUES (1) # comment\n; DROP TABLE t",
            "INSERT INTO t VALUES (1);;",
        ] {
            assert_eq!(
                validate(Driver::Mysql, stacked, true).unwrap_err().code,
                "database.sql_multiple_statements",
                "mysql stacked SQL not refused: {stacked}"
            );
        }

        // PostgreSQL escape strings, standard strings ending with backslash, and nested comments.
        for stacked in [
            r"INSERT INTO t VALUES (E'a\''); DROP TABLE t",
            r"INSERT INTO t VALUES ('a\'); DROP TABLE t",
            "/* outer /* inner */ */ INSERT INTO t VALUES (1); DROP TABLE t",
            "INSERT INTO t VALUES ($$a;b$$); DROP TABLE t",
        ] {
            assert_eq!(
                validate(Driver::Pgsql, stacked, true).unwrap_err().code,
                "database.sql_multiple_statements",
                "pgsql stacked SQL not refused: {stacked}"
            );
        }
        assert_eq!(
            validate(Driver::Pgsql, "INSERT INTO t VALUES ($$a;b--c$$)", true),
            Ok("INSERT INTO t VALUES ($$a;b--c$$)")
        );
    }

    #[test]
    fn enforces_the_read_function_and_verb_allowlists() {
        assert!(readable(
            Driver::Pgsql,
            "SELECT pg_catalog.pg_typeof(1), 'two;three'"
        ));
        assert!(!readable(Driver::Mysql, "SELECT pg_catalog.pg_typeof(1)"));
        assert!(readable(Driver::Pgsql, "SELECT count(*) FROM \"sample\""));
        assert!(readable(Driver::Mysql, "SELECT count(*) FROM `sample`"));
        assert!(!readable(Driver::Pgsql, "SELECT custom_function(1)"));
        assert!(!readable(Driver::Pgsql, "SELECT public.pg_typeof(1)"));
        assert!(!readable(Driver::Pgsql, "SELECT 1 /* comment */"));
        assert!(!readable(Driver::Pgsql, "SELECT 1 INTO temp_table"));
        assert!(!readable(Driver::Pgsql, "SELECT $$x$$"));
        assert!(!readable(Driver::Pgsql, "SELECT pg_sleep(10)"));
        assert!(!readable(
            Driver::Pgsql,
            "SELECT set_config('a', 'b', false)"
        ));
    }

    #[test]
    fn quoted_and_escaped_function_names_cannot_skip_the_allowlist() {
        for refused in [
            r#"SELECT U&"set_config" UESCAPE '!' ('statement_timeout', '0', false)"#,
            r#"SELECT U&"pg_terminate_backend" UESCAPE '!' (1)"#,
            r#"SELECT U&"!0073et_config" UESCAPE '!' ('a', 'b', false)"#,
            r#"SELECT u&"set_config"('a', 'b', false)"#,
            r#"SELECT U&"pg_catalog".U&"set_config" UESCAPE '!' ('a', 'b', false)"#,
            r#"SELECT pg_catalog.U&"set_config" UESCAPE '!' ('a', 'b', false)"#,
            r#"SELECT "pg_catalog"."set_config"('a', 'b', false)"#,
            r#"SELECT "pg_catalog"."pg_terminate_backend"(1)"#,
            r#"SELECT "Set_Config"('a', 'b', false)"#,
            r#"SELECT "COUNT"(*) FROM items"#,
            r#"SELECT "1custom"(1)"#,
            r#"SELECT "custom fn"(1)"#,
            r#"SELECT "pg_sleep" (1)"#,
            "SELECT 'x' (1)",
            "SELECT U&'d!0061ta' UESCAPE '!'",
            "SELECT ñ(1)",
            "SELECT 1 FROM pg_catalog.pg_class WHERE relname = U&'x'",
        ] {
            assert!(
                !readable(Driver::Pgsql, refused),
                "pgsql read passed: {refused}"
            );
            assert_eq!(
                validate(Driver::Pgsql, refused, false).unwrap_err().code,
                "database.query_refused",
                "{refused}"
            );
        }
        for refused in [
            "SELECT `sleep`(1)",
            "SELECT `1custom`(1)",
            "SELECT \"sleep\"(1)",
            "SELECT 'x' (1)",
        ] {
            assert!(
                !readable(Driver::Mysql, refused),
                "mysql read passed: {refused}"
            );
        }
        for allowed in [
            "SELECT count(*) FROM \"sample\" WHERE id IN (1, 2)",
            "SELECT pg_catalog.pg_typeof(1), lower(name) FROM \"tenant-42\".items",
            "SELECT \"count\"(*) FROM items",
            "SELECT u.id FROM users u WHERE u.id = 1",
            "SELECT u & 1 FROM t",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "SELECT EXISTS (SELECT 1)",
            "SELECT (1 + 2) * 3",
        ] {
            assert!(
                readable(Driver::Pgsql, allowed),
                "pgsql read refused: {allowed}"
            );
            assert_eq!(validate(Driver::Pgsql, allowed, false), Ok(allowed));
        }
        assert!(readable(Driver::Mysql, "SELECT `count`(*) FROM `items`"));
        assert!(readable(
            Driver::Mysql,
            "SELECT lower(`name`), (1 + 2) FROM `items` WHERE id IN (1, 2)"
        ));
    }

    #[test]
    fn validate_follows_orbits_order() {
        assert_eq!(
            validate(Driver::Pgsql, "  SELECT 1;\n", false),
            Ok("SELECT 1;")
        );
        assert_eq!(
            validate(Driver::Pgsql, "", false).unwrap_err().code,
            "validation.failed"
        );
        assert_eq!(
            validate(Driver::Pgsql, "SELECT 'a\0b'", true)
                .unwrap_err()
                .code,
            "validation.failed"
        );
        assert_eq!(
            validate(
                Driver::Pgsql,
                &format!("SELECT '{}'", "x".repeat(SQL_MAX)),
                false
            )
            .unwrap_err()
            .code,
            "validation.failed"
        );
        assert_eq!(
            validate(Driver::Pgsql, "SELECT 1; DELETE FROM t", true)
                .unwrap_err()
                .code,
            "database.sql_multiple_statements"
        );
        assert_eq!(
            validate(Driver::Pgsql, "DELETE FROM t", false)
                .unwrap_err()
                .code,
            "database.write_required"
        );
        assert_eq!(
            validate(Driver::Pgsql, "SELECT lo_unlink(1)", false)
                .unwrap_err()
                .code,
            "database.query_refused"
        );
        assert_eq!(
            validate(Driver::Pgsql, "DELETE FROM t", true),
            Ok("DELETE FROM t")
        );
    }
}
