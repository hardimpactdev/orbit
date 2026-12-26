//! The names stored messages, tool items and checkpoints held before they were Conn's, and the
//! rewrite each store runs over them once, at the schema version that introduced it. Nothing
//! else reads the former names.

/// `(former, current)`. Each former name carries its own delimiters, so prose that only
/// mentions one and JSON quoted inside a string stay as they are.
const RENAMED: [(&str, &str); 4] = [
    ("](t3-context://v1/", "](conn-context://v1/"),
    ("](t3-citation://v1/", "](conn-citation://v1/"),
    ("\"t3McpApp\":", "\"connMcpApp\":"),
    (
        "\"ref\":\"refs/t3/orchestration-v2/",
        "\"ref\":\"refs/conn/orchestration-v2/",
    ),
];

/// `text` under the current names, or `None` when it holds no former one.
#[must_use]
pub fn rename(text: &str) -> Option<String> {
    RENAMED
        .iter()
        .filter(|(former, _)| text.contains(former))
        .fold(None, |renamed, (former, current)| {
            Some(renamed.as_deref().unwrap_or(text).replace(former, current))
        })
}

/// The SQLite statement that does the same to `column` of every row in `table`, writing only the
/// rows that hold a former name.
#[must_use]
pub fn rename_sql(table: &str, column: &str) -> String {
    let (value, held) = RENAMED.iter().fold(
        (column.to_owned(), Vec::new()),
        |(value, mut held), (former, current)| {
            held.push(format!("instr({column}, '{former}') > 0"));
            (format!("replace({value}, '{former}', '{current}')"), held)
        },
    );
    format!(
        "UPDATE {table} SET {column} = {value} WHERE {};",
        held.join(" OR ")
    )
}

#[cfg(test)]
mod tests {
    use super::rename;

    #[test]
    fn renames_links_and_keys_but_not_prose_or_quoted_json() {
        assert_eq!(
            rename("[a](t3-context://v1/thread/thread_a) [q](t3-citation://v1/e/t/m?x=1)")
                .as_deref(),
            Some("[a](conn-context://v1/thread/thread_a) [q](conn-citation://v1/e/t/m?x=1)")
        );
        assert_eq!(
            rename(r#"{"output":{"t3McpApp":{"attachmentId":"a"}}}"#).as_deref(),
            Some(r#"{"output":{"connMcpApp":{"attachmentId":"a"}}}"#)
        );
        assert_eq!(
            rename(r#"{"id":"c","ref":"refs/t3/orchestration-v2/checkpoints/k/ordinal/1"}"#)
                .as_deref(),
            Some(r#"{"id":"c","ref":"refs/conn/orchestration-v2/checkpoints/k/ordinal/1"}"#)
        );
        for kept in [
            "the t3-context:// scheme and refs/t3/orchestration-v2/x",
            r#"{"text":"{\"t3McpApp\":{}}"}"#,
            "[a](conn-context://v1/thread/thread_a)",
        ] {
            assert_eq!(rename(kept), None, "{kept}");
        }
    }
}
