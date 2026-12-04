use std::sync::LazyLock;

use pcre2::bytes::Regex;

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

const READ_PRAGMAS: &[&str] = &[
    "collation_list",
    "compile_options",
    "database_list",
    "foreign_key_list",
    "function_list",
    "index_info",
    "index_list",
    "index_xinfo",
    "module_list",
    "pragma_list",
    "table_info",
    "table_list",
    "table_xinfo",
];

pub(super) fn trim(sql: &str) -> &str {
    sql.trim_matches([' ', '\t', '\n', '\r', '\0', '\x0b'])
}

pub(super) fn classify(sql: &str) -> (bool, bool) {
    static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)/\*.*?\*/").unwrap());
    static LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"--[^\n]*").unwrap());
    static PRAGMA: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\APRAGMA\s+([A-Za-z_]+)").unwrap());
    static CTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:INSERT|UPDATE|DELETE|REPLACE|CREATE|DROP|ALTER|TRUNCATE|GRANT|REVOKE)\b",
        )
        .unwrap()
    });
    let text = replace(&LINE, &replace(&BLOCK, sql));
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
        "PRAGMA" => !PRAGMA
            .captures(text.as_bytes())
            .ok()
            .flatten()
            .is_some_and(|captures| {
                let name = String::from_utf8_lossy(&captures[1]).to_ascii_lowercase();
                READ_PRAGMAS.contains(&name.as_str())
            }),
        "WITH" => CTE.is_match(text.as_bytes()).unwrap_or(true),
        verb => WRITE_VERBS.contains(&verb),
    };
    (multiple, write)
}

fn replace(regex: &Regex, input: &str) -> String {
    let mut output = String::new();
    let mut offset = 0;
    for result in regex.find_iter(input.as_bytes()) {
        let Ok(found) = result else {
            return input.to_owned();
        };
        output.push_str(&input[offset..found.start()]);
        output.push(' ');
        offset = found.end();
    }
    output.push_str(&input[offset..]);
    output
}

pub(super) fn readable(driver: &str, sql: &str) -> bool {
    if driver == "sqlite" {
        return true;
    }
    if sql.contains(['\\', '\0']) {
        return false;
    }
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)'(?:''|[^'])*'|"(?:""|[^"])*"|`(?:``|[^`])*`|--[^\n]*|\#[^\n]*|/\*[\s\S]*?\*/|[a-z_][a-z0-9_$]*|[^\s]"#).unwrap()
    });
    let Ok(raw) = TOKEN
        .find_iter(sql.as_bytes())
        .map(|token| token.map(|t| t.as_bytes()))
        .collect::<Result<Vec<_>, _>>()
    else {
        return false;
    };
    if raw.iter().any(|token| {
        token.starts_with(b"--") || token.starts_with(b"#") || token.starts_with(b"/*")
    }) {
        return false;
    }
    let tokens: Vec<_> = raw
        .iter()
        .map(|token| {
            let token = String::from_utf8_lossy(token);
            if token.starts_with("'") {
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
                && !matches!(raw[index][0], b'"' | b'`'))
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
                || (driver == "pgsql" && index >= 2 && at(index - 2) == Some("pg_catalog")))
    })
}

#[cfg(test)]
mod tests {
    use super::{classify, readable};

    #[test]
    fn checks_statement_boundaries_and_php_write_classes() {
        assert_eq!(classify(" -- heading\nSELECT 'a;b';"), (false, false));
        assert_eq!(classify("SELECT 1; SELECT 2"), (true, false));
        assert_eq!(
            classify("WITH data AS (DELETE FROM sample RETURNING id) SELECT id FROM data"),
            (false, true)
        );
        assert_eq!(classify("PRAGMA table_info(sample)"), (false, false));
        assert_eq!(classify("PRAGMA user_version=1"), (false, true));
    }

    #[test]
    fn enforces_the_network_read_function_and_verb_allowlists() {
        assert!(readable(
            "pgsql",
            "SELECT pg_catalog.pg_typeof(1), 'two;three'"
        ));
        assert!(readable("mysql", "SELECT count(*) FROM `sample`"));
        assert!(!readable("mysql", "SELECT pg_catalog.pg_typeof(1)"));
        assert!(!readable("mysql", "SELECT custom_function(1)"));
        assert!(!readable("pgsql", "SELECT 1 /* comment */"));
        assert!(!readable("pgsql", "SELECT 1 INTO temp_table"));
        assert!(readable("sqlite", "PRAGMA table_info(sample)"));
    }
}
