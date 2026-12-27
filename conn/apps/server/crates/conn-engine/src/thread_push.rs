//! The legacy `thread_push_outbox` table of the retired Orbit Hub thread index
//! (`conn:thread:record`).
//!
//! Plan 227, phase 2D-7 removed the thread title upload: the engine no longer inserts, refreshes,
//! reads, delivers or retries rows here, and Conn Server has no sender. [`SCHEMA`] stays as it was, so
//! every store opens and migrates as before, and the rows an older release left stay byte for
//! byte. Retention still treats a thread with a row as protected and compaction copies the table
//! verbatim (`retention.rs`). Nothing else reads, sends or deletes the rows.

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS thread_push_outbox (
  thread_id       TEXT PRIMARY KEY,
  title           TEXT NOT NULL,
  next_attempt_ms INTEGER NOT NULL,
  attempts        INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS thread_push_outbox_due ON thread_push_outbox(next_attempt_ms);
";

#[cfg(test)]
#[path = "thread_push_tests.rs"]
mod tests;
