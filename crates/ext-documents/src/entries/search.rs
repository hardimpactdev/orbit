//! Full-text search over the Project tree and the current version of each text file.

use super::{
    Connection, Entry, HostResult, Kind, ParentView, State, Version, database_error, decode_cursor,
    encode_cursor, internal, invalid, invalid_cursor, page_size,
};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization as _;

#[derive(Deserialize)]
pub(crate) struct Search {
    q: String,
    #[serde(default)]
    state: State,
    kind: Option<Kind>,
    cursor: Option<String>,
    limit: Option<u16>,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Scope {
    project: i64,
    terms: String,
    state: State,
    kind: Option<Kind>,
}

#[derive(Deserialize, Serialize)]
struct Position {
    score_bits: u64,
    id: i64,
}

pub(crate) async fn search(
    db: &Connection,
    project: i64,
    input: Search,
) -> HostResult<(Vec<Entry>, Option<String>)> {
    let limit = page_size(input.limit)?;
    let q = input.q.trim();
    if q.is_empty() || q.chars().count() > 200 || q.contains('\0') {
        return Err(invalid("q", "Use 1 to 200 characters without NUL."));
    }
    // Quote each term so user input can't become FTS column selectors or operators.
    let terms = q
        .split_whitespace()
        .map(|term| {
            format!(
                "\"{}\"",
                term.nfc().collect::<String>().replace('"', "\"\"")
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    let scope = Scope {
        project,
        terms,
        state: input.state,
        kind: input.kind,
    };
    let marker = input
        .cursor
        .as_deref()
        .map(|cursor| {
            let (previous, position): (Scope, Position) = decode_cursor(cursor)?;
            if previous != scope
                || position.id < 1
                || !f64::from_bits(position.score_bits).is_finite()
            {
                return Err(invalid_cursor());
            }
            Ok(position)
        })
        .transpose()?;
    let expression = format!(
        "project : \"{project}\" AND {{name path body}} : ({})",
        scope.terms
    );
    let rows = db
        .query(concat!(
            "SELECT ",
            entry_columns!(),
            ",
            substr(s.path, 1, max(0, length(s.path) - length(e.name) - 1)),
            EXISTS (
                WITH RECURSIVE parents(id, parent_id, archived_at) AS (
                    SELECT id, parent_id, archived_at FROM project_document_entries
                    WHERE project_id = ?1 AND id = e.parent_id
                    UNION ALL
                    SELECT p.id, p.parent_id, p.archived_at FROM parents a
                    JOIN project_document_entries p ON p.project_id = ?1 AND p.id = a.parent_id
                ) SELECT 1 FROM parents WHERE archived_at IS NOT NULL
            ) AS ancestor_archived, s.rank
         FROM project_document_search s
         JOIN project_document_entries e ON e.id = s.rowid
         LEFT JOIN project_document_versions v ON v.id = e.current_version_id
         WHERE e.project_id = ?1 AND project_document_search MATCH ?2
           AND s.rank MATCH 'bm25(0.0, 8.0, 2.0, 1.0, 0.0)'
           AND (?3 IS NULL OR e.kind = ?3)
           AND (?4 IS NULL OR (e.archived_at IS NOT NULL OR ancestor_archived) = ?4)
           AND (?5 IS NULL OR (s.rank, e.id) > (?5, ?6))
         ORDER BY s.rank, e.id LIMIT ?7"
        ))
        .bind(project)
        .bind(expression)
        .bind(scope.kind.map(Kind::as_str))
        .bind(scope.state.archived())
        .bind(marker.as_ref().map(|p| f64::from_bits(p.score_bits)))
        .bind(marker.as_ref().map(|p| p.id))
        .bind(i64::from(limit) + 1)
        .select()
        .await
        .map_err(database_error)?;
    let data = rows
        .iter()
        .take(usize::from(limit))
        .map(|row| {
            Entry::from_row(
                row,
                project,
                ParentView {
                    path: &row.try_get::<String>(16).map_err(database_error)?,
                    archived: row.try_get(17).map_err(database_error)?,
                },
            )
        })
        .collect::<HostResult<Vec<_>>>()?;
    let next = if rows.len() > data.len() {
        let last = &rows[data.len() - 1];
        let rank: f64 = last.try_get(18).map_err(database_error)?;
        Some(encode_cursor((
            scope,
            Position {
                score_bits: rank.to_bits(),
                id: data.last().ok_or_else(internal)?.id,
            },
        ))?)
    } else {
        None
    };
    Ok((data, next))
}

pub(crate) async fn index_body(
    db: &Connection,
    entry: i64,
    version: i64,
    body: Option<&str>,
) -> HostResult<()> {
    db.query("UPDATE project_document_search SET body = ?1, body_version = ?2 WHERE rowid = ?3")
        .bind(body)
        .bind(version)
        .bind(entry)
        .update()
        .await
        .map_err(database_error)?;
    Ok(())
}

pub(crate) async fn unindexed_versions(db: &Connection) -> HostResult<Vec<(i64, Version)>> {
    db.query(
        "SELECT e.id, v.id, v.number, v.media_type, v.size_bytes, v.sha256,
                     v.created_at, (SELECT name FROM nodes WHERE id = v.created_by_node), v.storage_key
              FROM project_document_search s JOIN project_document_entries e ON e.id = s.rowid
              JOIN project_document_versions v ON v.id = e.current_version_id
              WHERE s.body_version IS NOT v.id",
    )
    .select()
    .await
    .map_err(database_error)?
    .iter()
    .map(|row| {
        Ok((
            row.try_get(0).map_err(database_error)?,
            Version::from_row(row, row.try_get(1).map_err(database_error)?, 2)?,
        ))
    })
    .collect()
}
