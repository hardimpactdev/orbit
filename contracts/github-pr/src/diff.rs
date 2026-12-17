//! Pure unified diff patch builders and path validation helpers for GitHub pull requests.

use serde_json::{Value, json};

use crate::normalize::text;

/// Returns `true` when `s` is a valid 7..=64-character hex commit SHA.
#[must_use]
pub fn is_sha(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns `true` when `files` (GitHub REST `/pulls/{n}/files` entries) contains a change from `old` to `new`.
#[must_use]
pub fn contains_file(files: &[Value], old: &str, new: &str) -> bool {
    files.iter().any(|f| {
        let path = text(f, "filename");
        let previous = text(f, "previous_filename");
        let old_path = if previous.is_empty() { path } else { previous };
        old_path == old && path == new
    })
}

/// Parses a 1-based positive diff page cursor (rejecting leading zeroes, empty strings, or >7 digits).
#[must_use]
pub fn parse_diff_page_cursor(cursor: Option<&str>) -> Option<u32> {
    let Some(cursor) = cursor else {
        return Some(1);
    };
    if cursor.is_empty()
        || cursor.len() > 7
        || cursor.starts_with('0')
        || !cursor.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    cursor.parse::<u32>().ok().filter(|page| *page >= 1)
}

/// Builds a canonical unified `patch` JSON envelope (`patch`, `truncated`, `nextCursor`, optional `omittedFileStats`)
/// from GitHub REST `/files` entries.
#[must_use]
pub fn files_patch(files: &[Value]) -> Value {
    let mut patch = String::new();
    let mut omitted = Vec::new();
    for file in files {
        let Some(filename) = file.get("filename").and_then(Value::as_str) else {
            continue;
        };
        let status = text(file, "status").trim().to_lowercase();
        let hunks = text(file, "patch");
        let added = file.get("additions").and_then(Value::as_i64).unwrap_or(0);
        let deleted = file.get("deletions").and_then(Value::as_i64).unwrap_or(0);
        if hunks.is_empty() && added + deleted > 0 {
            omitted.push(json!({"path": filename, "additions": added, "deletions": deleted}));
        }
        let previous = text(file, "previous_filename");
        let old = if status == "renamed" && !previous.is_empty() {
            previous
        } else {
            filename
        };
        patch.push_str(&format!(
            "diff --git {} {}\n",
            quote_path(&format!("a/{old}")),
            quote_path(&format!("b/{filename}"))
        ));
        match status.as_str() {
            "added" => patch.push_str("new file mode 100644\n"),
            "removed" => patch.push_str("deleted file mode 100644\n"),
            "renamed" => patch.push_str(&format!(
                "similarity index {}%\nrename from {}\nrename to {}\n",
                if !hunks.is_empty() || added + deleted > 0 {
                    0
                } else {
                    100
                },
                quote_path(old),
                quote_path(filename)
            )),
            _ => {}
        }
        patch.push_str(&format!(
            "--- {}\n+++ {}\n",
            if status == "added" {
                "/dev/null".into()
            } else {
                quote_path(&format!("a/{old}"))
            },
            if status == "removed" {
                "/dev/null".into()
            } else {
                quote_path(&format!("b/{filename}"))
            }
        ));
        if !hunks.is_empty() {
            patch.push_str(hunks);
            if !hunks.ends_with('\n') {
                patch.push('\n');
            }
        }
    }
    let mut result = json!({"patch": patch, "truncated": !omitted.is_empty(), "nextCursor": null});
    if !omitted.is_empty() {
        result["omittedFileStats"] = json!(omitted);
    }
    result
}

/// Quotes a git diff path using C-style escapes when it contains quotes, backslashes, or control characters.
#[must_use]
pub fn quote_path(path: &str) -> String {
    let mut body = String::new();
    let mut quoted = false;
    for ch in path.chars() {
        let escape = match ch {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\u{7}' => Some("\\a"),
            '\u{8}' => Some("\\b"),
            '\t' => Some("\\t"),
            '\n' => Some("\\n"),
            '\u{b}' => Some("\\v"),
            '\u{c}' => Some("\\f"),
            '\r' => Some("\\r"),
            _ => None,
        };
        if let Some(escape) = escape {
            body.push_str(escape);
            quoted = true;
        } else if ch < ' ' || ch == '\u{7f}' {
            use std::fmt::Write;
            let _ = write!(body, "\\{:03o}", ch as u32);
            quoted = true;
        } else {
            body.push(ch);
        }
    }
    if quoted { format!("\"{body}\"") } else { body }
}
