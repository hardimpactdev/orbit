//! Seek visible descriptors in either direction. A run fork is an ordered list of
//! source ranges and markers. Only the range that owns the anchor starts partway in.
use super::{StoreResult, err, parse, timeline::Segment};
use crate::{HistoryView, history, transcript::RowSink};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

pub(super) struct Timeline(pub(super) Vec<Segment>);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Older,
    Newer,
}

pub(super) struct Key {
    segment: usize,
    ordinal: i64,
    id: String,
}

impl Key {
    fn new(segment: usize, item: &Value) -> Self {
        Self {
            segment,
            ordinal: item["ordinal"].as_i64().unwrap_or(-1),
            id: item["id"].as_str().unwrap_or_default().to_owned(),
        }
    }
}

pub(crate) fn seek_sql(direction: Direction, view: HistoryView, bounded: bool) -> String {
    let (index, filter) = if view == HistoryView::Messages {
        (
            "thread_message_rows",
            " AND descriptor ->> '$.type' IN ('user_message','assistant_message')",
        )
    } else {
        ("history_outline_rows", "")
    };
    let (cmp, order) = if direction == Direction::Older {
        ("<", "DESC")
    } else {
        (">", "ASC")
    };
    let bound = if bounded {
        format!(" AND (ordinal,id) {cmp} (?2,?3)")
    } else {
        String::new()
    };
    format!(
        "SELECT descriptor FROM history_rows INDEXED BY {index}
        WHERE thread_id=?1 AND kind='turnItems'{filter}{bound}
        ORDER BY ordinal {order},id {order}"
    )
}

fn matches_view(item: &Value, view: HistoryView) -> bool {
    view != HistoryView::Messages
        || matches!(
            item["type"].as_str(),
            Some("user_message" | "assistant_message")
        )
}

fn push(
    rows: &mut history::IndexRows,
    visibility: &str,
    source: &str,
    item: Value,
) -> StoreResult<()> {
    let bytes = item["bytes"].as_u64().and_then(|n| usize::try_from(n).ok());
    rows.push(visibility, json!(source), item["id"].clone(), item, bytes)?;
    Ok(())
}

impl Timeline {
    /// Resolve a stored descriptor by primary key or a generated marker by id.
    /// A cursor may name a work row even when paging the messages view.
    pub(super) fn anchor(
        &self,
        conn: &Connection,
        source_id: Option<&str>,
        id: &str,
        view: HistoryView,
    ) -> StoreResult<Option<(Key, Value)>> {
        for (i, segment) in self.0.iter().enumerate() {
            let (source, visibility) = match segment {
                Segment::Items {
                    source, visibility, ..
                }
                | Segment::Marker {
                    source, visibility, ..
                } => (source, visibility),
            };
            if source_id.is_some_and(|s| s != source) {
                continue;
            }
            let item = match segment {
                Segment::Marker { item, .. } if item["id"] == id => item.clone(),
                Segment::Marker { .. } => continue,
                Segment::Items { .. } => {
                    let mut lookup = conn
                        .prepare_cached(
                            "SELECT descriptor FROM history_rows
                         WHERE thread_id=?1 AND kind='turnItems' AND id=?2",
                        )
                        .map_err(err)?;
                    let Some(text) = lookup
                        .query_row(params![source, id], |row| row.get::<_, String>(0))
                        .optional()
                        .map_err(err)?
                    else {
                        continue;
                    };
                    parse(text)?
                }
            };
            if !segment.shows(&item) || !matches_view(&item, view) {
                continue;
            }
            let key = Key::new(i, &item);
            let mut rows = history::IndexRows::default();
            push(&mut rows, visibility, source, item)?;
            return Ok(rows.0.pop().map(|row| (key, row)));
        }
        Ok(None)
    }

    /// The legacy cursor's positional fallback is needed only if its id disappeared.
    /// Stream compact descriptors up to that boundary, never retaining the prefix.
    pub(super) fn cursor_key(
        &self,
        conn: &Connection,
        cursor: &history::Cursor,
    ) -> StoreResult<Option<Key>> {
        if let Some(ordinal) = cursor.ordinal
            && let Some(segment) = self.0.iter().position(|segment| {
                matches!(segment, Segment::Items { source, .. } if source == &cursor.source_thread)
            })
        {
            return Ok(Some(Key { segment, ordinal, id: cursor.source_item.clone() }));
        }
        let mut position = 0;
        let mut found = None;
        self.walk(
            conn,
            None,
            Direction::Newer,
            HistoryView::Timeline,
            |i, _, source, item| {
                let stop = if cursor.inclusive {
                    source == cursor.source_thread
                        && item["ordinal"].as_u64().unwrap_or(position) > cursor.position
                } else {
                    position >= cursor.position
                };
                position += 1;
                if stop {
                    found = Some(Key::new(i, &item));
                }
                Ok(!stop)
            },
        )?;
        Ok(found)
    }

    fn walk(
        &self,
        conn: &Connection,
        anchor: Option<&Key>,
        direction: Direction,
        view: HistoryView,
        mut visit: impl FnMut(usize, &str, &str, Value) -> StoreResult<bool>,
    ) -> StoreResult<()> {
        for at in 0..self.0.len() {
            let i = if direction == Direction::Older {
                self.0.len() - 1 - at
            } else {
                at
            };
            if anchor.is_some_and(|key| {
                if direction == Direction::Older {
                    i > key.segment
                } else {
                    i < key.segment
                }
            }) {
                continue;
            }
            let bound = anchor.filter(|key| key.segment == i);
            let Some(segment) = self.0.get(i) else {
                break;
            };
            match segment {
                Segment::Marker {
                    source,
                    visibility,
                    item,
                } => {
                    if bound.is_none()
                        && matches_view(item, view)
                        && !visit(i, visibility, source, item.clone())?
                    {
                        break;
                    }
                }
                Segment::Items {
                    source, visibility, ..
                } => {
                    let mut stmt = conn
                        .prepare_cached(&seek_sql(direction, view, bound.is_some()))
                        .map_err(err)?;
                    let mut rows = match bound {
                        Some(k) => stmt.query(params![source, k.ordinal, k.id]),
                        None => stmt.query([source]),
                    }
                    .map_err(err)?;
                    while let Some(row) = rows.next().map_err(err)? {
                        let item = parse(row.get(0).map_err(err)?)?;
                        if segment.shows(&item) && !visit(i, visibility, source, item)? {
                            return Ok(());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Return nearest first, including one descriptor past the byte or row budget.
    pub(super) fn neighbors(
        &self,
        conn: &Connection,
        anchor: Option<&Key>,
        direction: Direction,
        view: HistoryView,
        limit: usize,
    ) -> StoreResult<Vec<Value>> {
        let mut rows = history::IndexRows::default();
        let mut bytes = 0;
        self.walk(
            conn,
            anchor,
            direction,
            view,
            |_, visibility, source, item| {
                if view != HistoryView::Conversation || history::is_conversation_item(&item) {
                    bytes += item["bytes"].as_u64().unwrap_or(0);
                }
                push(&mut rows, visibility, source, item)?;
                Ok(rows.0.len() <= limit
                    && (rows.0.len() == 1
                        || bytes <= history::PAGE_POLICY.max_encoded_bytes as u64))
            },
        )?;
        Ok(rows.0)
    }
}
