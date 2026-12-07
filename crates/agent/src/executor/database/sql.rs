//! The checks a caller's SQL passes before `database.read` or `database.write` runs it, in Orbit's order
//! (`DatabaseRead::assertReadable` in PHP; `sql_validation.rs` and `public_sql.rs::validate_sql` in the old Rust
//! Gateway on `feat/gateway-rust-migration`). Ported for PostgreSQL only, with the `regex` crate in place of PCRE2.
//!
//! A read runs inside a READ ONLY transaction too; these checks keep a read to the listed verbs and functions, so a
//! function with side effects never runs on the read path.

use std::sync::LazyLock;

use regex::Regex;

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

/// Checks a caller's SQL in Orbit's order and answers it trimmed: present and at most [`SQL_MAX`] bytes, one statement,
/// a write only with `write`, and a read only with the read verbs and functions.
pub fn validate(sql: &str, write: bool) -> Result<&str, Refused> {
    let sql = trim(sql);
    if sql.is_empty() || sql.len() > SQL_MAX {
        return Err(Refused {
            code: "validation.failed",
            message: "SQL statement is required and must be at most 16384 characters.",
        });
    }
    let (multiple, mutating) = classify(sql);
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
    if !write && !readable(sql) {
        return Err(Refused {
            code: "database.query_refused",
            message: "The read calls a statement, verb or function that a read may not use.",
        });
    }
    Ok(sql)
}

/// Whether the SQL holds more than one statement, and whether its verb writes.
fn classify(sql: &str) -> (bool, bool) {
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)/\*.*?\*/").unwrap());
    static LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"--[^\n]*").unwrap());
    static CTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:INSERT|UPDATE|DELETE|REPLACE|CREATE|DROP|ALTER|TRUNCATE|GRANT|REVOKE)\b",
        )
        .unwrap()
    });
    let text = LINE
        .replace_all(&BLOCK.replace_all(sql, " "), " ")
        .into_owned();
    let statements = text.trim_matches([' ', '\t', '\n', '\r', '\0', '\x0b', ';']);
    let mut single = false;
    let mut double = false;
    let mut multiple = false;
    for (index, c) in statements.bytes().enumerate() {
        match c {
            b'\'' if !double => single = !single,
            b'"' if !single => double = !double,
            b';' if !single && !double && !trim(&statements[index + 1..]).is_empty() => {
                multiple = true;
                break;
            }
            _ => {}
        }
    }
    let text = text.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let verb: String = text.chars().take_while(char::is_ascii_alphabetic).collect();
    let write = match verb.to_ascii_uppercase().as_str() {
        "" => true,
        "WITH" => CTE.is_match(text),
        verb => WRITE_VERBS.contains(&verb),
    };
    (multiple, write)
}

/// Orbit's read allowlist: a read starts with a read verb, names no write word outside quotes, calls only listed
/// functions (or `pg_catalog.` ones), holds no comment, backslash, NUL or `$` and ends at its only semicolon.
fn readable(sql: &str) -> bool {
    if sql.contains(['\\', '\0']) {
        return false;
    }
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)'(?:''|[^'])*'|"(?:""|[^"])*"|`(?:``|[^`])*`|--[^\n]*|#[^\n]*|/\*[\s\S]*?\*/|[a-z_][a-z0-9_$]*|[^\s]"#).unwrap()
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
                token
                    .get(1..end)
                    .unwrap_or_default()
                    .replace("\"\"", "\"")
                    .replace("``", "`")
                    .to_ascii_lowercase()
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
        if !word.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
            || at(index + 1) != Some("(")
        {
            return true;
        }
        let allowed = FUNCTIONS.split_ascii_whitespace().any(|v| v == word)
            || ["as", "in", "exists", "over", "filter", "select", "values"].contains(&word);
        allowed
            && (index == 0
                || at(index - 1) != Some(".")
                || (index >= 2 && at(index - 2) == Some("pg_catalog")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_statement_boundaries_and_write_classes() {
        assert_eq!(classify(" -- heading\nSELECT 'a;b';"), (false, false));
        assert_eq!(classify("SELECT 1; SELECT 2"), (true, false));
        assert_eq!(
            classify("WITH data AS (DELETE FROM sample RETURNING id) SELECT id FROM data"),
            (false, true)
        );
        assert_eq!(classify("UPDATE t SET a = 1"), (false, true));
    }

    #[test]
    fn enforces_the_read_function_and_verb_allowlists() {
        assert!(readable("SELECT pg_catalog.pg_typeof(1), 'two;three'"));
        assert!(readable("SELECT count(*) FROM \"sample\""));
        assert!(!readable("SELECT custom_function(1)"));
        assert!(!readable("SELECT public.pg_typeof(1)"));
        assert!(!readable("SELECT 1 /* comment */"));
        assert!(!readable("SELECT 1 INTO temp_table"));
        assert!(!readable("SELECT $$x$$"));
        assert!(!readable("SELECT pg_sleep(10)"));
        assert!(!readable("SELECT set_config('a', 'b', false)"));
    }

    #[test]
    fn validate_follows_orbits_order() {
        assert_eq!(validate("  SELECT 1;\n", false), Ok("SELECT 1;"));
        assert_eq!(validate("", false).unwrap_err().code, "validation.failed");
        assert_eq!(
            validate(&format!("SELECT '{}'", "x".repeat(SQL_MAX)), false)
                .unwrap_err()
                .code,
            "validation.failed"
        );
        assert_eq!(
            validate("SELECT 1; DELETE FROM t", true).unwrap_err().code,
            "database.sql_multiple_statements"
        );
        assert_eq!(
            validate("DELETE FROM t", false).unwrap_err().code,
            "database.write_required"
        );
        assert_eq!(
            validate("SELECT lo_unlink(1)", false).unwrap_err().code,
            "database.query_refused"
        );
        assert_eq!(validate("DELETE FROM t", true), Ok("DELETE FROM t"));
    }
}
