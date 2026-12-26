//! The schema the store creates at open, the projection collections, and the upgrade steps.

use rusqlite::Connection;
use serde_json::json;

use super::search::{index_message, refold_message_search_once};
use super::{Draft, Store, StoreResult, err};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS mcp_app_model_context (
 thread_id TEXT NOT NULL, item_id TEXT NOT NULL, server TEXT NOT NULL, tool TEXT NOT NULL, text TEXT NOT NULL, updated_at TEXT NOT NULL, PRIMARY KEY(thread_id,item_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS events (
  seq       INTEGER PRIMARY KEY,
  thread_id TEXT NOT NULL,
  command_id TEXT,
  type      TEXT NOT NULL,
  streaming INTEGER NOT NULL DEFAULT 0,
  event     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS events_by_thread ON events(thread_id, seq);
CREATE INDEX IF NOT EXISTS events_streaming_by_seq ON events(seq) WHERE streaming = 1;
CREATE INDEX IF NOT EXISTS created_runs_by_command ON events(command_id, seq) WHERE type = 'run.created';
CREATE TABLE IF NOT EXISTS threads (
  id          TEXT PRIMARY KEY,
  project_id  TEXT NOT NULL,
  deleted     INTEGER NOT NULL DEFAULT 0,
  activity_at TEXT NOT NULL,
  thread      TEXT NOT NULL,
  shell       TEXT
);
-- Separate from activity_at, which also moves for metadata and unchanged roster frames.
-- Older databases start with no observation. Never seed this from a visit or a restart.
CREATE TABLE IF NOT EXISTS thread_work_progress (
  thread_id TEXT PRIMARY KEY,
  observed_ms INTEGER NOT NULL
) WITHOUT ROWID;
-- The context size each model of a thread runs with, as the Hub gave it when the thread first
-- ran that model, else as the provider first reported it. A later catalog, a turn on another
-- model, a restart and the retention sweep leave it as it is.
CREATE TABLE IF NOT EXISTS thread_context_windows (
  thread_id TEXT NOT NULL,
  instance  TEXT NOT NULL,
  model     TEXT NOT NULL,
  tokens    INTEGER NOT NULL,
  PRIMARY KEY (thread_id, instance, model)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS threads_usage_limited ON threads(id)
WHERE deleted=0 AND json_extract(shell,'$.status')='failed' AND json_extract(shell,'$.lastErrorClass')='usage_limit';
CREATE INDEX IF NOT EXISTS threads_active_shell ON threads(deleted)
WHERE deleted = 0 AND shell IS NOT NULL AND json_extract(shell, '$.archivedAt') IS NULL;
CREATE INDEX IF NOT EXISTS threads_by_root ON threads(json_extract(shell, '$.lineage.rootThreadId'))
WHERE deleted = 0 AND shell IS NOT NULL AND json_extract(shell, '$.archivedAt') IS NULL;
-- The delegated children of a thread, for Orbit's task history export (`task_history.rs`).
-- `json_valid` keeps a malformed stored record out of the index instead of failing its write.
CREATE INDEX IF NOT EXISTS threads_by_delegated_parent
ON threads(json_extract(thread, '$.delegatedFrom.threadId'), id)
WHERE deleted = 0 AND json_valid(thread);
CREATE TABLE IF NOT EXISTS fork_history (
  fork_id TEXT PRIMARY KEY,
  run_ids TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS entities (
  thread_id TEXT NOT NULL,
  kind      TEXT NOT NULL,
  id        TEXT NOT NULL,
  first_seq INTEGER NOT NULL,
  seq       INTEGER NOT NULL,
  ordinal   INTEGER,
  body      TEXT NOT NULL,
  PRIMARY KEY (thread_id, kind, id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS entities_waiting_secrets
ON entities(thread_id, json_extract(body, '$.updatedAt') DESC, id DESC)
WHERE kind = 'turnItems' AND json_extract(body, '$.type') = 'secret_request'
  AND json_extract(body, '$.status') = 'waiting';
CREATE INDEX IF NOT EXISTS mcp_app_items ON entities(id, thread_id) WHERE kind='turnItems';
-- A thread's turn items in timeline order, read row by row (the transcript, projections).
CREATE INDEX IF NOT EXISTS turn_items_in_order ON entities(thread_id, ordinal, id)
WHERE kind = 'turnItems';
-- The runs with a Stop request, for the visibility rule.
CREATE INDEX IF NOT EXISTS turn_item_interrupts ON entities(thread_id, json_extract(body, '$.runId'))
WHERE kind = 'turnItems' AND json_extract(body, '$.type') = 'run_interrupt_request';
-- A child's current and past tasks in its parent, for work progress propagation.
CREATE INDEX IF NOT EXISTS subagents_by_child ON entities(thread_id, body ->> '$.childThreadId')
WHERE kind = 'subagents';
-- Active background turn items (`shell::background_items`).
CREATE INDEX IF NOT EXISTS entities_active_background_items
ON entities(thread_id, first_seq)
WHERE kind = 'turnItems'
  AND json_extract(body, '$.type') IN ('command_execution', 'dynamic_tool', 'subagent')
  AND json_extract(body, '$.status') IN ('pending', 'running', 'waiting');
-- Rolled-back runs (`shell::background_items`).
CREATE INDEX IF NOT EXISTS entities_rolled_back_runs
ON entities(thread_id, id)
WHERE kind = 'runs' AND json_valid(body) AND json_extract(body, '$.status') = 'rolled_back';
-- Failed compaction turn items (`shell::silent_run_sql`).
CREATE INDEX IF NOT EXISTS entities_failed_compactions
ON entities(thread_id, json_extract(body, '$.runId'))
WHERE kind = 'turnItems'
  AND json_extract(body, '$.type') = 'compaction'
  AND json_extract(body, '$.status') = 'failed';
-- Threads that own a task in a linked environment (`has_remote_tasks`), for the shell trim.
CREATE INDEX IF NOT EXISTS remote_task_owners ON entities(thread_id)
WHERE kind = 'subagents' AND json_type(body, '$.remoteChild') = 'object';
-- Annotation runs are gone: annotations are claimed, not queued.
DROP INDEX IF EXISTS queued_annotation_runs;
-- A thread's rows changed after a sequence (`thread_changes_after`).
CREATE INDEX IF NOT EXISTS entities_by_seq ON entities(thread_id, seq);
CREATE TABLE IF NOT EXISTS projects (
  id             TEXT PRIMARY KEY,
  workspace_root TEXT NOT NULL UNIQUE,
  body           TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS shell_changes (
  seq  INTEGER PRIMARY KEY,
  item TEXT NOT NULL
);
-- Final message texts for `searchThreads` as they read (`readable_search_text`), case and
-- accents folded (`fold.rs`). Trigram tokens
-- make LIKE '%q%' an index lookup for queries of three or more characters. `message_keys`
-- gives each message a stable rowid.
CREATE VIRTUAL TABLE IF NOT EXISTS message_search USING fts5(text, tokenize = 'trigram');
CREATE TABLE IF NOT EXISTS message_keys (
  id          INTEGER PRIMARY KEY,
  thread_id   TEXT NOT NULL,
  message_id  TEXT NOT NULL,
  UNIQUE (thread_id, message_id)
);
CREATE TABLE IF NOT EXISTS turn_item_positions (
  thread_id TEXT NOT NULL,
  item_id TEXT NOT NULL,
  ordinal INTEGER NOT NULL,
  PRIMARY KEY (thread_id, item_id)
);
CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value INTEGER NOT NULL
);
-- Folders whose repository may still hold the refs, config and branches an older server named
-- (`repository_names.rs`). A row goes once its repository was renamed.
CREATE TABLE IF NOT EXISTS former_repositories (
  folder TEXT PRIMARY KEY
) WITHOUT ROWID;
-- The No project's id, so it keeps its id and threads when its folder moves.
CREATE TABLE IF NOT EXISTS scratch_project (
  only       INTEGER PRIMARY KEY CHECK (only = 1),
  project_id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS receipts (
  command_id   TEXT PRIMARY KEY,
  command_type TEXT NOT NULL,
  sequence     INTEGER NOT NULL
);
-- The store's high-water mark reads the newest receipt at open.
CREATE INDEX IF NOT EXISTS receipts_by_sequence ON receipts(sequence);
CREATE INDEX IF NOT EXISTS recovery_stops_by_sequence ON receipts(sequence)
WHERE command_type IN ('thread.stop', 'thread.settle', 'thread.auto-settle');
";

/// What the scheduled sweep deleted of an expired thread (`maintenance.rs`), and what a
/// compaction stubbed (`retention.rs`): the sequence of the `thread.created` boundary written,
/// the highest run ordinal the thread had, so a new run never takes an old run's id, and the
/// provider conversations it used.
pub(crate) const LEGACY_CLEANUP_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS legacy_cleanup (
  thread_id   TEXT PRIMARY KEY,
  cleaned_ms  INTEGER NOT NULL,
  through_seq INTEGER NOT NULL,
  run_ordinal INTEGER NOT NULL,
  providers   TEXT NOT NULL
) WITHOUT ROWID;
";

/// SQLite probes the primary table for each expression-index row on a WITHOUT ROWID
/// table. With large tool output those probes read overflow pages even when the query
/// selects only the expression. Keep the compact descriptors in their own B-tree.
/// Triggers cover imports, replacements and deletes in the same writer transaction.
pub(super) fn history_index(conn: &Connection) -> StoreResult<()> {
    const MESSAGE_META_KEY: &str = "history_message_descriptors_v1";
    let tx = conn.unchecked_transaction().map_err(err)?;
    let has_table = tx
        .prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='history_rows'")
        .and_then(|mut stmt| stmt.exists([]))
        .map_err(err)?;
    if has_table
        && tx
            .prepare("SELECT 1 FROM meta WHERE key = ?1")
            .and_then(|mut stmt| stmt.exists([MESSAGE_META_KEY]))
            .map_err(err)?
    {
        return Ok(());
    }
    let item = include_str!("../outline_row.sql");
    let control = include_str!("control_row.sql");
    let select = format!(
        "SELECT thread_id,kind,id,ifnull(ordinal,-1),first_seq,
        CASE
          WHEN kind='turnItems' THEN {item}
          WHEN NOT json_valid(body) THEN json_object('id',id,'invalid',1)
          WHEN kind='messages' THEN json_object(
            'runId',body ->> '$.runId',
            'special',body ->> '$.delegatedCompletion' IS NOT NULL OR body ->> '$.workflowScript'=1,
            'streaming',coalesce(body ->> '$.streaming'=1,0),
            'bytes',length(CAST(body AS BLOB)))
          ELSE {control}
        END"
    );
    let kinds = "('turnItems','messages','runs','attempts','nodes','providerTurns','subagents',
                'checkpoints','checkpointScopes','plans','contextHandoffs','runtimeRequests')";
    let insert = format!(
        "INSERT OR REPLACE INTO history_rows {select}
        FROM (SELECT NEW.thread_id AS thread_id, NEW.kind AS kind, NEW.id AS id,
                     NEW.ordinal AS ordinal, NEW.first_seq AS first_seq, NEW.body AS body)
        WHERE kind IN {kinds};"
    );
    let delete =
        "DELETE FROM history_rows WHERE thread_id=OLD.thread_id AND kind=OLD.kind AND id=OLD.id;";
    let turn_item_messages_index = "CREATE INDEX IF NOT EXISTS history_turn_item_messages
        ON history_rows(thread_id,descriptor ->> '$.messageId')
        WHERE kind='turnItems'
          AND descriptor ->> '$.type' IN ('user_message','assistant_message')
          AND descriptor ->> '$.messageId' IS NOT NULL;";
    if has_table {
        tx.execute_batch(&format!(
            "DROP TRIGGER IF EXISTS history_insert;
             DROP TRIGGER IF EXISTS history_update;
             DROP TRIGGER IF EXISTS history_delete;
             CREATE TRIGGER history_insert AFTER INSERT ON entities BEGIN {insert} END;
             CREATE TRIGGER history_update AFTER UPDATE ON entities BEGIN {delete} {insert} END;
             CREATE TRIGGER history_delete AFTER DELETE ON entities BEGIN {delete} END;
             INSERT OR REPLACE INTO history_rows {select} FROM entities WHERE kind='messages';
             {turn_item_messages_index}
             INSERT OR REPLACE INTO meta (key, value) VALUES ('{MESSAGE_META_KEY}', 1);"
        ))
        .map_err(err)?;
        return tx.commit().map_err(err);
    }
    tx.execute_batch(&format!("
        CREATE TABLE history_rows (
            thread_id TEXT NOT NULL, kind TEXT NOT NULL, id TEXT NOT NULL,
            ordinal INTEGER NOT NULL, first_seq INTEGER NOT NULL, descriptor TEXT NOT NULL,
            PRIMARY KEY(thread_id,kind,id)
        ) WITHOUT ROWID;
        INSERT INTO history_rows {select} FROM entities WHERE kind IN {kinds};
        CREATE TRIGGER history_insert AFTER INSERT ON entities BEGIN {insert} END;
        CREATE TRIGGER history_update AFTER UPDATE ON entities BEGIN {delete} {insert} END;
        CREATE TRIGGER history_delete AFTER DELETE ON entities BEGIN {delete} END;
        DROP INDEX IF EXISTS thread_outline_rows;
        CREATE INDEX history_outline_rows ON history_rows(thread_id,ordinal,id) WHERE kind='turnItems';
        CREATE INDEX thread_message_rows ON history_rows(thread_id,ordinal,id)
            WHERE kind='turnItems' AND descriptor ->> '$.type' IN ('user_message','assistant_message');
        {turn_item_messages_index}
        CREATE INDEX history_questions ON history_rows(thread_id,descriptor ->> '$.requestId')
            WHERE kind='turnItems' AND descriptor ->> '$.type' IN ('user_input_request','approval_request');
        CREATE INDEX history_stops ON history_rows(thread_id,descriptor ->> '$.runId')
            WHERE kind='turnItems' AND descriptor ->> '$.type'='run_interrupt_request';
        CREATE INDEX history_messages ON history_rows(thread_id,descriptor ->> '$.runId') WHERE kind='messages';
        CREATE INDEX history_special_messages ON history_rows(thread_id,id)
            WHERE kind='messages' AND descriptor ->> '$.special'=1;
        CREATE INDEX history_cohort ON history_rows(thread_id,kind,
            CASE WHEN kind='providerTurns' THEN descriptor ->> '$.runAttemptId' ELSE descriptor ->> '$.runId' END)
            WHERE kind NOT IN ('turnItems','messages');
        CREATE INDEX history_active ON history_rows(thread_id,kind,descriptor ->> '$.status')
            WHERE kind NOT IN ('turnItems','messages');
        CREATE INDEX history_node ON history_rows(thread_id,descriptor ->> '$.parentNodeId') WHERE kind='subagents';
        CREATE INDEX history_latest_run ON history_rows(thread_id,ordinal,first_seq) WHERE kind='runs';
        CREATE INDEX history_hidden ON history_rows(thread_id,kind)
            WHERE descriptor ->> '$.status' IN ('queued','cancelled','rolled_back','superseded');
        INSERT OR REPLACE INTO meta (key, value) VALUES ('{MESSAGE_META_KEY}', 1);
    ")).map_err(err)?;
    tx.commit().map_err(err)
}

/// The projection collections of `OrchestrationV2ThreadProjection`, in its field order.
pub(super) const COLLECTIONS: [&str; 15] = [
    "runs",
    "attempts",
    "nodes",
    "subagents",
    "providerSessions",
    "providerThreads",
    "providerTurns",
    "runtimeRequests",
    "messages",
    "plans",
    "turnItems",
    "checkpointScopes",
    "checkpoints",
    "contextHandoffs",
    "contextTransfers",
];

/// Every event type [`collection_of`] maps to a row, as SQL, for the rowless-event reads. The
/// `rowless_events_by_thread` index is built from it at open; a test holds it to `collection_of`.
macro_rules! row_event_types {
    () => {
        "'run.created','run.updated','run-attempt.created','run-attempt.updated','node.updated',
  'subagent.updated','provider-session.attached','provider-session.updated',
  'provider-thread.updated','provider-turn.updated','runtime-request.updated',
  'message.updated','plan.updated','turn-item.updated','checkpoint-scope.created',
  'checkpoint.captured','context-handoff.updated','context-transfer.created',
  'context-transfer.updated'"
    };
}
pub(super) use row_event_types;

pub(super) const ROW_EVENT_TYPES: &str = row_event_types!();

/// The projection collection an event type replaces an entity in. One line per event kind.
pub(super) fn collection_of(event_type: &str) -> Option<&'static str> {
    Some(match event_type {
        "run.created" | "run.updated" => "runs",
        "run-attempt.created" | "run-attempt.updated" => "attempts",
        "node.updated" => "nodes",
        "subagent.updated" => "subagents",
        "provider-session.attached" | "provider-session.updated" => "providerSessions",
        "provider-thread.updated" => "providerThreads",
        "provider-turn.updated" => "providerTurns",
        "runtime-request.updated" => "runtimeRequests",
        "message.updated" => "messages",
        "plan.updated" => "plans",
        "turn-item.updated" => "turnItems",
        "checkpoint-scope.created" => "checkpointScopes",
        "checkpoint.captured" => "checkpoints",
        "context-handoff.updated" => "contextHandoffs",
        "context-transfer.created" | "context-transfer.updated" => "contextTransfers",
        _ => return None,
    })
}

/// Whether `table` has `column`; SQLite compares column names without case.
fn has_column(conn: &Connection, table: &str, column: &str) -> StoreResult<bool> {
    conn.prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2 COLLATE NOCASE")
        .and_then(|mut stmt| stmt.exists([table, column]))
        .map_err(err)
}

/// The condition that a `json_each` row of a selection's options is option `id`. The options are
/// a list of `{id, value}`, or an object by ID.
fn is_option(id: &str) -> String {
    format!("key = '{id}' OR CASE WHEN type = 'object' THEN value ->> '$.id' END = '{id}'")
}

/// Schema steps beyond `CREATE ... IF NOT EXISTS`, by `PRAGMA user_version`.
pub(super) fn migrate(conn: &Connection) -> StoreResult<()> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(err)?;
    if version < 1 {
        // 1: index the messages a store written before search had.
        let rows: Vec<(String, String, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT thread_id, id, COALESCE(json_extract(body, '$.text'), '') FROM entities
                     WHERE kind = 'messages' AND COALESCE(json_extract(body, '$.streaming'), 0) = 0",
                )
                .map_err(err)?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .map_err(err)?
                .collect::<rusqlite::Result<_>>()
                .map_err(err)?
        };
        for (thread_id, message_id, text) in rows {
            index_message(conn, &thread_id, &message_id, &text)?;
        }
        conn.execute_batch("PRAGMA user_version = 1").map_err(err)?;
    }
    if version < 2 {
        // 2: the streaming rows a turn end deletes (`compact_streaming`), without reading the
        // thread's other events.
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS events_streaming ON events(thread_id) WHERE streaming = 1;
             PRAGMA user_version = 2;",
        )
        .map_err(err)?;
    }
    if version < 3 {
        // 3: streaming rows stay in the log (upstream's buffered delivery), so the index for their
        // deletion goes. A log written before keeps its gaps; nothing reads it as dense.
        conn.execute_batch(
            "DROP INDEX IF EXISTS events_streaming;
             PRAGMA user_version = 3;",
        )
        .map_err(err)?;
    }
    if version < 4 {
        // 4: backfill `subagentCount` on existing stored shells so idle parents show their
        // count immediately after an upgrade instead of waiting for their next write.
        conn.execute_batch(
            "UPDATE threads
             SET shell = json_set(
               shell,
               '$.subagentCount',
               (SELECT COUNT(*) FROM entities WHERE entities.thread_id = threads.id AND entities.kind = 'subagents')
             )
             WHERE deleted = 0
               AND shell IS NOT NULL
               AND EXISTS (
                 SELECT 1 FROM entities WHERE entities.thread_id = threads.id AND entities.kind = 'subagents'
               );
             PRAGMA user_version = 4;",
        )
        .map_err(err)?;
    }
    // A store a pre-merge build of the readable-search change wrote is at 6, with
    // `message_keys.search_text`. The index holds that text now, so the column goes and the
    // store is 5 again, and step 6 runs on it. The refold below rebuilds its index.
    let version = if version == 6 && has_column(conn, "message_keys", "search_text")? {
        let tx = conn.unchecked_transaction().map_err(err)?;
        tx.execute_batch(
            "ALTER TABLE message_keys DROP COLUMN search_text;
             PRAGMA user_version = 5;",
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
        5
    } else {
        version
    };
    if version <= 5 {
        // 5: a receipt names what it answers for and records a refusal (upstream's
        // `CommandReceiptV2`). A receipt from before names no owner, so a retry of it is
        // refused rather than replayed for a thread nothing proves. A store a pre-merge build
        // wrote may lack them at 5, so each column is added where it is missing. One
        // transaction: the columns and the version land together or not at all.
        let tx = conn.unchecked_transaction().map_err(err)?;
        for column in ["owner_kind", "owner_id", "error"] {
            if !has_column(&tx, "receipts", column)? {
                tx.execute_batch(&format!("ALTER TABLE receipts ADD COLUMN {column} TEXT"))
                    .map_err(err)?;
            }
        }
        if version < 5 {
            tx.execute_batch("PRAGMA user_version = 5").map_err(err)?;
        }
        tx.commit().map_err(err)?;
    }
    if version < 6 {
        // 6: a model name now runs as it is, so the threads and runs from before say what theirs
        // stood for. Claude Opus 4.6 ran with its 1M window unless the thread chose 200k. And
        // Grok's placeholder kept the session's own model, whatever it was.
        let tx = conn.unchecked_transaction().map_err(err)?;
        let session_model = conn_provider::SESSION_MODEL_OPTION;
        let placeholder = conn_provider::GROK_PLACEHOLDER_MODEL;
        for (model, option, value) in [
            ("claude-opus-4-6", "contextWindow", "1m"),
            (placeholder, session_model, placeholder),
        ] {
            for (table, column, rows) in [
                ("threads", "thread", "1"),
                ("threads", "shell", "1"),
                // By thread, so the primary key finds the runs without reading other rows.
                (
                    "entities",
                    "body",
                    "kind = 'runs' AND thread_id IN (SELECT id FROM threads)",
                ),
            ] {
                tx.execute_batch(&format!(
                    "UPDATE {table} SET {column} = json_set({column}, '$.modelSelection.options',
                       json_insert(COALESCE({column} -> '$.modelSelection.options', '[]'), '$[#]',
                         json('{{\"id\":\"{option}\",\"value\":\"{value}\"}}')))
                     WHERE {rows} AND json_valid({column})
                       AND {column} ->> '$.modelSelection.model' = '{model}'
                       AND NOT EXISTS (SELECT 1 FROM json_each({column}, '$.modelSelection.options')
                         WHERE {has})",
                    has = is_option(option),
                ))
                .map_err(err)?;
            }
        }
        // A malformed row reads as no value instead of failing the open.
        let field = |row: &str, read: &str| {
            format!("CASE WHEN json_valid({row}.body) THEN {row}.body {read} END")
        };
        // An existing thread also keeps the context size it last showed for each model it ran,
        // over today's catalog, unless it chose one. Claude and Codex show it on the turn, the
        // ACP agents on the provider thread, for the newest run there. A session's own model is
        // not known by name, so its size is not kept.
        let (instance, model) = (
            field("run", "->> '$.providerInstanceId'"),
            field("run", "->> '$.modelSelection.model'"),
        );
        let on_turns = format!(
            "SELECT t.id AS thread_id, {instance} AS instance, {model} AS model, {tokens} AS tokens,
               ROW_NUMBER() OVER (
                 PARTITION BY t.id, {instance}, {model} ORDER BY turn.first_seq DESC) AS place
             FROM threads t
             CROSS JOIN entities turn ON turn.thread_id = t.id AND turn.kind = 'providerTurns'
             CROSS JOIN entities attempt ON attempt.thread_id = t.id
               AND attempt.kind = 'attempts' AND attempt.id = {attempt}
             CROSS JOIN entities run ON run.thread_id = t.id AND run.kind = 'runs'
               AND run.id = {run}
             WHERE t.deleted = 0 AND {tokens} > 0
               AND NOT EXISTS (SELECT 1 FROM json_each({options}) WHERE {chose} OR {session})",
            tokens = field("turn", "->> '$.tokenUsage.maxTokens'"),
            attempt = field("turn", "->> '$.runAttemptId'"),
            run = field("attempt", "->> '$.runId'"),
            options = field("run", "-> '$.modelSelection.options'"),
            chose = is_option("contextWindow"),
            session = is_option(session_model),
        );
        let on_threads = format!(
            "SELECT t.id AS thread_id, {instance} AS instance, {model} AS model, {tokens} AS tokens,
               ROW_NUMBER() OVER (PARTITION BY t.id, shown.id ORDER BY run.ordinal DESC) AS place
             FROM threads t
             CROSS JOIN entities shown ON shown.thread_id = t.id AND shown.kind = 'providerThreads'
             CROSS JOIN entities run ON run.thread_id = t.id AND run.kind = 'runs'
               AND {on} = shown.id
             WHERE t.deleted = 0 AND {tokens} > 0
               AND NOT EXISTS (SELECT 1 FROM json_each({options}) WHERE {session})",
            tokens = field("shown", "->> '$.contextUsage.maxTokens'"),
            on = field("run", "->> '$.providerThreadId'"),
            options = field("run", "-> '$.modelSelection.options'"),
            session = is_option(session_model),
        );
        for shown in [on_turns, on_threads] {
            tx.execute_batch(&format!(
                "INSERT OR IGNORE INTO thread_context_windows (thread_id, instance, model, tokens)
                 SELECT thread_id, instance, model, tokens FROM ({shown})
                 WHERE place = 1 AND instance IS NOT NULL AND model IS NOT NULL
                   AND model <> '{SESSION_MODEL}'",
                SESSION_MODEL = crate::commands::SESSION_MODEL,
            ))
            .map_err(err)?;
        }
        tx.execute_batch("PRAGMA user_version = 6").map_err(err)?;
        tx.commit().map_err(err)?;
    }
    if version < 7 {
        // 7: links, MCP app references and checkpoint refs take Conn's names. The refs
        // themselves move with `SqliteEngine::rename_repositories`, in every folder a thread or
        // project works in or has checkpoints of, each once it can be read.
        let tx = conn.unchecked_transaction().map_err(err)?;
        for (table, column) in [
            ("events", "event"),
            ("entities", "body"),
            ("threads", "thread"),
            ("threads", "shell"),
        ] {
            tx.execute_batch(&conn_contract::stored_names::rename_sql(table, column))
                .map_err(err)?;
        }
        tx.execute_batch(
            "INSERT OR IGNORE INTO former_repositories (folder)
             SELECT folder FROM (
               SELECT workspace_root AS folder FROM projects
               UNION SELECT json_extract(body, '$.cwd') FROM entities
                 WHERE kind = 'checkpointScopes' AND json_valid(body)
               UNION SELECT json_extract(thread, '$.worktreePath') FROM threads
                 WHERE json_valid(thread)
               UNION SELECT json_extract(thread, '$.folderPath') FROM threads
                 WHERE json_valid(thread)
             ) WHERE folder IS NOT NULL;
             PRAGMA user_version = 7;",
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
    }
    // A receipt's own time, which its expiry reads (`maintenance.rs`): its sequence is the
    // answer, often an older event of a quiet thread. Receipts from before count from the
    // upgrade: the column's default is the time it was added, so adding it rewrites no row.
    if !has_column(conn, "receipts", "created_ms")? {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        conn.execute_batch(&format!(
            "ALTER TABLE receipts ADD COLUMN created_ms INTEGER NOT NULL DEFAULT {now_ms}"
        ))
        .map_err(err)?;
    }
    conn.execute_batch("CREATE INDEX IF NOT EXISTS receipts_by_created ON receipts(created_ms)")
        .map_err(err)?;
    // The index holds folded text as it reads, so a search without accents finds an accented
    // message written before the upgrade (upstream indexes `remove_diacritics(readableSearchText)`).
    refold_message_search_once(conn, &mut |event| {
        eprintln!("conn-engine: {}", event.line())
    })?;
    Ok(())
}

impl Store {
    /// Older native subagents had a provider row and a parent link, but no active
    /// provider pointer. Only restore an unambiguous, untouched native child.
    pub(super) fn restore_native_child_threads(&mut self) -> StoreResult<()> {
        const KEY: &str = "native_child_active_provider_v1";
        if self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key = ?1)",
                [KEY],
                |r| r.get::<_, bool>(0),
            )
            .map_err(err)?
        {
            return Ok(());
        }
        let mut tx = self.tx()?;
        let children = {
            let mut stmt = tx.tx.prepare(
                "WITH children AS MATERIALIZED (
                     SELECT id, json_extract(thread, '$.lineage.parentThreadId') AS parent_id FROM threads
                     WHERE deleted = 0 AND json_extract(thread, '$.activeProviderThreadId') IS NULL
                       AND json_extract(thread, '$.lineage.relationshipToParent') = 'subagent'
                 )
                 SELECT child.id, provider.id FROM children child
                 JOIN entities link ON link.thread_id = child.parent_id AND link.kind = 'subagents'
                     AND json_extract(link.body, '$.childThreadId') = child.id
                 JOIN entities provider ON provider.thread_id = child.id AND provider.kind = 'providerThreads'
                     AND provider.id = json_extract(link.body, '$.providerThreadId')
                 WHERE json_extract(link.body, '$.origin') = 'provider_native'
                   AND json_extract(provider.body, '$.appThreadId') = child.id
                   AND json_extract(provider.body, '$.nativeThreadRef.nativeId') IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM entities other WHERE other.thread_id = child.id
                       AND (other.kind = 'runs' OR (other.kind = 'providerThreads' AND other.id != provider.id
                           AND json_extract(other.body, '$.appThreadId') = child.id
                           AND json_extract(other.body, '$.nativeThreadRef.nativeId') IS NOT NULL)))
                   AND NOT EXISTS (SELECT 1 FROM events e WHERE e.thread_id = child.id AND e.type = 'thread.provider-switched')"
            ).map_err(err)?;
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(err)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(err)?
        };
        for (child, provider) in children {
            if let Some(mut thread) = tx.thread(&child)? {
                thread["activeProviderThreadId"] = json!(provider);
                // Existing clients resuming an event cursor must see the repair too.
                tx.append(
                    Draft::new(&child, "thread.metadata-updated", thread).payload_instance(),
                )?;
            }
        }
        tx.tx
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, 1)",
                [KEY],
            )
            .map_err(err)?;
        tx.commit(None)?;
        Ok(())
    }
}
