//! Serialized per-thread [`ThreadActor`] and [`ThreadActorHub`] backed by the 4-table
//! [`TurnStore`] SQLite sink (M2.3).
//!
//! Each active thread owns one serialized Tokio task holding:
//! - In-RAM [`LiveTurnState`] (bounded items and bytes; zero SQLite writes per token).
//! - Direct RAM fan-out to all attached subscribers (`LiveFrame::Begin` / `Append` / `Replace` /
//!   `Clear` / `TurnSettled`).
//! - Periodic ~3 second `active_draft` flush timer for `SIGKILL` crash recovery.
//! - Atomic `{ thread_id, have_turn_idx }` multi-device mid-turn sync (`subscribe_sync`):
//!   returns settled turns `> have_turn_idx` + exact in-RAM `LiveTurn` snapshot + live delta
//!   channel starting at the exact UTF-8 byte offset with zero gaps or duplicates.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use conn_proto::{
    LiveFrame, ThreadSnapshot, Turn, TurnItem, TurnItemKind, TurnItemStatus, TurnStatus,
};
use conn_provider::ProviderEvent;
use tokio::sync::{mpsc, oneshot};

use crate::lock;
use crate::turn_store::{ActiveDraft, TurnReceipt, TurnStore};

/// Environment toggle for the M2.3 turn-blob store (`CONN_TURN_STORE=0` disables it).
pub const TURN_STORE_ENV: &str = "CONN_TURN_STORE";

/// Environment override for the mid-turn `active_draft` crash-recovery flush interval in ms
/// (default `3000` ms = ~3 seconds).
pub const DRAFT_FLUSH_MS_ENV: &str = "CONN_DRAFT_FLUSH_MS";

/// Default mid-turn `active_draft` crash-recovery flush interval (~3 seconds).
pub const DEFAULT_DRAFT_FLUSH_INTERVAL: Duration = Duration::from_secs(3);

/// Maximum active thread actors retained in memory by one [`ThreadActorHub`].
const MAX_ACTIVE_ACTORS: usize = 64;
/// Safety ceiling on UTF-8 bytes held in RAM for a single streaming item (4 MiB).
/// Oversized items are explicitly truncated (head+tail) rather than silently dropped.
const MAX_LIVE_ITEM_BYTES: usize = crate::tool_tiering::MAX_COLD_OUTPUT_BYTES;
/// Bounded command queue capacity per thread actor.
const ACTOR_COMMAND_CAP: usize = 256;
/// Bounded live-frame channel capacity per attached subscriber.
const SUBSCRIBER_CHANNEL_CAP: usize = 256;

/// Returns whether the M2.3 turn-blob store is enabled (`true` unless `CONN_TURN_STORE=0|false|off|no`).
#[must_use]
pub fn turn_store_enabled() -> bool {
    match std::env::var(TURN_STORE_ENV) {
        Ok(val) => !matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

/// Resolves the configured `active_draft` flush interval (`CONN_DRAFT_FLUSH_MS`, default 3000 ms).
#[must_use]
pub fn configured_draft_flush_interval() -> Duration {
    std::env::var(DRAFT_FLUSH_MS_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms.clamp(50, 60_000)))
        .unwrap_or(DEFAULT_DRAFT_FLUSH_INTERVAL)
}

/// Parameters for starting a new turn on a [`ThreadActor`].
#[derive(Clone, Debug)]
pub struct StartTurnInput {
    /// Optional client idempotency key checked against `receipts` and in-flight turn state.
    pub command_id: Option<String>,
    pub turn_id: String,
    pub user_item_id: Option<String>,
    pub user_text: Option<String>,
    pub now_ms: i64,
}

/// Result of [`ThreadActorHub::start_turn`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartTurnOutcome {
    /// A new turn started at `turn_idx`.
    Started { turn_idx: u64, turn_id: String },
    /// `command_id` was already processed; returns the prior receipt without duplicating work.
    Duplicate(TurnReceipt),
}

/// Multi-device mid-turn sync payload returned by [`ThreadActorHub::subscribe_sync`].
pub struct SyncSubscription {
    pub thread_id: String,
    pub next_turn_idx: u64,
    pub settled_turns: Vec<Turn>,
    pub live_snapshot: Vec<LiveFrame>,
    pub live_rx: mpsc::Receiver<LiveFrame>,
}

impl std::fmt::Debug for SyncSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncSubscription")
            .field("thread_id", &self.thread_id)
            .field("next_turn_idx", &self.next_turn_idx)
            .field("settled_turns", &self.settled_turns.len())
            .field("live_snapshot", &self.live_snapshot.len())
            .finish_non_exhaustive()
    }
}

struct LiveTurnItem {
    id: String,
    run_id: Option<String>,
    ordinal: Option<i64>,
    kind: TurnItemKind,
    status: TurnItemStatus,
    epoch: u64,
    text: String,
    created_at_ms: i64,
    updated_at_ms: i64,
    metadata_json: Option<Vec<u8>>,
}

struct LiveTurnState {
    turn_idx: u64,
    turn_id: String,
    command_id: Option<String>,
    created_at_ms: i64,
    epoch: u64,
    items: Vec<LiveTurnItem>,
    dirty: bool,
}

impl LiveTurnState {
    fn to_turn(&self, thread_id: &str, status: TurnStatus, completed_at_ms: Option<i64>) -> Turn {
        let items = self
            .items
            .iter()
            .map(|item| TurnItem {
                id: item.id.clone(),
                turn_id: Some(self.turn_id.clone()),
                run_id: item.run_id.clone(),
                ordinal: item.ordinal,
                kind: item.kind.clone(),
                status: match status {
                    TurnStatus::Running => item.status,
                    TurnStatus::Completed => {
                        if item.status == TurnItemStatus::Streaming {
                            TurnItemStatus::Completed
                        } else {
                            item.status
                        }
                    }
                    TurnStatus::Interrupted => {
                        if item.status == TurnItemStatus::Streaming {
                            TurnItemStatus::Cancelled
                        } else {
                            item.status
                        }
                    }
                    TurnStatus::Failed => {
                        if item.status == TurnItemStatus::Streaming {
                            TurnItemStatus::Failed
                        } else {
                            item.status
                        }
                    }
                },
                text: item.text.clone(),
                created_at_ms: item.created_at_ms,
                updated_at_ms: completed_at_ms.unwrap_or(item.updated_at_ms),
                metadata_json: item.metadata_json.clone(),
            })
            .collect();
        Turn {
            turn_idx: self.turn_idx,
            turn_id: self.turn_id.clone(),
            thread_id: thread_id.to_owned(),
            status,
            created_at_ms: self.created_at_ms,
            completed_at_ms,
            items,
        }
    }

    fn snapshot_frames(&self, thread_id: &str) -> Vec<LiveFrame> {
        self.items
            .iter()
            .map(|item| LiveFrame::Replace {
                thread_id: thread_id.to_owned(),
                item_id: item.id.clone(),
                run_id: item.run_id.clone(),
                kind: item.kind.clone(),
                ordinal: item.ordinal,
                epoch: item.epoch,
                text: item.text.clone(),
                item_shell_json: item.metadata_json.clone(),
            })
            .collect()
    }
}

struct SubscriberEntry {
    tx: mpsc::Sender<LiveFrame>,
}

enum ActorCommand {
    StartTurn {
        input: StartTurnInput,
        reply: oneshot::Sender<Result<StartTurnOutcome, String>>,
    },
    AppendDelta {
        item_id: String,
        run_id: Option<String>,
        kind: TurnItemKind,
        ordinal: Option<i64>,
        delta: String,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), String>>,
    },
    ReplaceItem {
        item_id: String,
        run_id: Option<String>,
        kind: TurnItemKind,
        ordinal: Option<i64>,
        text: String,
        status: TurnItemStatus,
        metadata_json: Option<Vec<u8>>,
        now_ms: i64,
        reply: oneshot::Sender<Result<(), String>>,
    },
    SettleTurn {
        status: TurnStatus,
        completed_at_ms: i64,
        reply: oneshot::Sender<Result<Turn, String>>,
    },
    SubscribeSync {
        have_turn_idx: Option<u64>,
        reply: oneshot::Sender<Result<SyncSubscription, String>>,
    },
    FlushDraftNow {
        reply: oneshot::Sender<Result<bool, String>>,
    },
    EvictIfIdle {
        reply: oneshot::Sender<bool>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

struct ThreadActor {
    thread_id: String,
    store: Arc<TurnStore>,
    next_turn_idx: u64,
    next_epoch: u64,
    live_turn: Option<LiveTurnState>,
    subscribers: Vec<SubscriberEntry>,
}

impl ThreadActor {
    fn bump_epoch(&mut self) -> u64 {
        self.next_epoch = self.next_epoch.wrapping_add(1).max(1);
        self.next_epoch
    }

    fn broadcast(&mut self, frame: LiveFrame) {
        self.subscribers
            .retain(|sub| match sub.tx.try_send(frame.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_) | mpsc::error::TrySendError::Closed(_)) => {
                    // Disconnect lagged or closed subscribers cleanly so they resync via
                    // `{ thread_id, have_turn_idx }` instead of silently dropping frames.
                    false
                }
            });
    }

    async fn handle_start_turn(
        &mut self,
        input: StartTurnInput,
    ) -> Result<StartTurnOutcome, String> {
        // 1. Check in-flight idempotency.
        if let Some(cmd_id) = input.command_id.as_deref()
            && let Some(live) = &self.live_turn
            && live.command_id.as_deref() == Some(cmd_id)
        {
            return Ok(StartTurnOutcome::Duplicate(TurnReceipt {
                command_id: cmd_id.to_owned(),
                thread_id: self.thread_id.clone(),
                command_type: "turn.start".to_owned(),
                turn_idx: Some(live.turn_idx),
                created_at_ms: live.created_at_ms,
                result_blob: Vec::new(),
            }));
        }

        // 2. Check durable SQLite receipts idempotency on spawn_blocking.
        if let Some(cmd_id) = input.command_id.clone() {
            let store = Arc::clone(&self.store);
            let existing = tokio::task::spawn_blocking(move || store.get_receipt(&cmd_id))
                .await
                .map_err(|e| format!("thread_actor join error: {e}"))??;
            if let Some(receipt) = existing {
                return Ok(StartTurnOutcome::Duplicate(receipt));
            }
        }

        if self.live_turn.is_some() {
            return Err(format!(
                "thread `{}` already has a running turn",
                self.thread_id
            ));
        }

        let turn_idx = self.next_turn_idx;
        let epoch = self.bump_epoch();
        let mut items = Vec::new();
        if let Some(user_text) = input.user_text {
            let user_item_id = input
                .user_item_id
                .unwrap_or_else(|| format!("user-{}", input.turn_id));
            let item_epoch = self.bump_epoch();
            items.push(LiveTurnItem {
                id: user_item_id.clone(),
                run_id: Some(input.turn_id.clone()),
                ordinal: Some(0),
                kind: TurnItemKind::UserMessage,
                status: TurnItemStatus::Completed,
                epoch: item_epoch,
                text: user_text.clone(),
                created_at_ms: input.now_ms,
                updated_at_ms: input.now_ms,
                metadata_json: None,
            });
            self.broadcast(LiveFrame::Replace {
                thread_id: self.thread_id.clone(),
                item_id: user_item_id,
                run_id: Some(input.turn_id.clone()),
                kind: TurnItemKind::UserMessage,
                ordinal: Some(0),
                epoch: item_epoch,
                text: user_text,
                item_shell_json: None,
            });
        }

        self.live_turn = Some(LiveTurnState {
            turn_idx,
            turn_id: input.turn_id.clone(),
            command_id: input.command_id,
            created_at_ms: input.now_ms,
            epoch,
            items,
            dirty: true,
        });

        Ok(StartTurnOutcome::Started {
            turn_idx,
            turn_id: input.turn_id,
        })
    }

    fn handle_append_delta(
        &mut self,
        item_id: String,
        run_id: Option<String>,
        kind: TurnItemKind,
        ordinal: Option<i64>,
        delta: String,
        now_ms: i64,
    ) -> Result<(), String> {
        let Some(live) = self.live_turn.as_mut() else {
            return Err(format!(
                "thread `{}` has no active turn for append_delta",
                self.thread_id
            ));
        };
        if delta.is_empty() {
            return Ok(());
        }
        let next_epoch = self.next_epoch.wrapping_add(1).max(1);
        let thread_id = self.thread_id.clone();

        if let Some(item) = live.items.iter_mut().find(|i| i.id == item_id) {
            if item.text.len().saturating_add(delta.len()) > MAX_LIVE_ITEM_BYTES {
                let mut combined = String::with_capacity(item.text.len() + delta.len());
                combined.push_str(&item.text);
                combined.push_str(&delta);
                item.text = crate::tool_tiering::truncate_head_tail(&combined, MAX_LIVE_ITEM_BYTES)
                    .unwrap_or(combined);
                item.updated_at_ms = now_ms;
                live.dirty = true;
                let frame = LiveFrame::Replace {
                    thread_id,
                    item_id,
                    run_id: item.run_id.clone(),
                    kind: item.kind.clone(),
                    ordinal: item.ordinal,
                    epoch: item.epoch,
                    text: item.text.clone(),
                    item_shell_json: item.metadata_json.clone(),
                };
                self.broadcast(frame);
                return Ok(());
            }
            let offset = item.text.len() as u64;
            item.text.push_str(&delta);
            item.updated_at_ms = now_ms;
            if item.ordinal.is_none() {
                item.ordinal = ordinal;
            }
            if run_id.is_some() {
                item.run_id.clone_from(&run_id);
            }
            live.dirty = true;
            let frame = LiveFrame::Append {
                thread_id,
                item_id,
                run_id: item.run_id.clone(),
                kind: item.kind.clone(),
                epoch: item.epoch,
                offset,
                delta,
            };
            self.broadcast(frame);
            return Ok(());
        }

        let bounded_delta =
            crate::tool_tiering::truncate_head_tail(&delta, MAX_LIVE_ITEM_BYTES).unwrap_or(delta);
        self.next_epoch = next_epoch;
        let epoch = next_epoch;
        let resolved_ordinal = ordinal.or(Some(live.items.len() as i64));
        live.items.push(LiveTurnItem {
            id: item_id.clone(),
            run_id: run_id.clone(),
            ordinal: resolved_ordinal,
            kind: kind.clone(),
            status: TurnItemStatus::Streaming,
            epoch,
            text: bounded_delta.clone(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            metadata_json: None,
        });
        live.dirty = true;

        self.broadcast(LiveFrame::Begin {
            thread_id: thread_id.clone(),
            item_id: item_id.clone(),
            run_id: run_id.clone(),
            kind: kind.clone(),
            ordinal: resolved_ordinal,
            epoch,
            created_at_ms: now_ms,
        });
        self.broadcast(LiveFrame::Append {
            thread_id,
            item_id,
            run_id,
            kind,
            epoch,
            offset: 0,
            delta: bounded_delta,
        });
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each argument corresponds to a canonical TurnItem field"
    )]
    fn handle_replace_item(
        &mut self,
        item_id: String,
        run_id: Option<String>,
        kind: TurnItemKind,
        ordinal: Option<i64>,
        text: String,
        status: TurnItemStatus,
        metadata_json: Option<Vec<u8>>,
        now_ms: i64,
    ) -> Result<(), String> {
        let Some(live) = self.live_turn.as_mut() else {
            return Err(format!(
                "thread `{}` has no active turn for replace_item",
                self.thread_id
            ));
        };
        let text =
            crate::tool_tiering::truncate_head_tail(&text, MAX_LIVE_ITEM_BYTES).unwrap_or(text);
        let thread_id = self.thread_id.clone();

        if let Some(item) = live.items.iter_mut().find(|i| i.id == item_id) {
            let is_pure_extension =
                item.kind == kind && text.starts_with(&item.text) && text.len() > item.text.len();
            if is_pure_extension {
                let offset = item.text.len() as u64;
                let delta = text[item.text.len()..].to_owned();
                item.text = text;
                item.status = status;
                item.updated_at_ms = now_ms;
                if metadata_json.is_some() {
                    item.metadata_json = metadata_json;
                }
                live.dirty = true;
                let frame = LiveFrame::Append {
                    thread_id,
                    item_id,
                    run_id: item.run_id.clone(),
                    kind: item.kind.clone(),
                    epoch: item.epoch,
                    offset,
                    delta,
                };
                self.broadcast(frame);
                return Ok(());
            }
            let next_epoch = self.next_epoch.wrapping_add(1).max(1);
            self.next_epoch = next_epoch;
            item.epoch = next_epoch;
            item.kind = kind.clone();
            item.status = status;
            item.text = text.clone();
            item.updated_at_ms = now_ms;
            if ordinal.is_some() {
                item.ordinal = ordinal;
            }
            if run_id.is_some() {
                item.run_id.clone_from(&run_id);
            }
            if metadata_json.is_some() {
                item.metadata_json.clone_from(&metadata_json);
            }
            live.dirty = true;
            let frame = LiveFrame::Replace {
                thread_id,
                item_id,
                run_id: item.run_id.clone(),
                kind,
                ordinal: item.ordinal,
                epoch: item.epoch,
                text,
                item_shell_json: item.metadata_json.clone(),
            };
            self.broadcast(frame);
            return Ok(());
        }

        let next_epoch = self.next_epoch.wrapping_add(1).max(1);
        self.next_epoch = next_epoch;
        let epoch = next_epoch;
        let resolved_ordinal = ordinal.or(Some(live.items.len() as i64));
        live.items.push(LiveTurnItem {
            id: item_id.clone(),
            run_id: run_id.clone(),
            ordinal: resolved_ordinal,
            kind: kind.clone(),
            status,
            epoch,
            text: text.clone(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            metadata_json: metadata_json.clone(),
        });
        live.dirty = true;
        self.broadcast(LiveFrame::Replace {
            thread_id,
            item_id,
            run_id,
            kind,
            ordinal: resolved_ordinal,
            epoch,
            text,
            item_shell_json: metadata_json,
        });
        Ok(())
    }

    async fn flush_draft(&mut self) -> Result<bool, String> {
        let Some(live) = self.live_turn.as_ref() else {
            return Ok(false);
        };
        if !live.dirty {
            return Ok(false);
        }
        let now_ms = live
            .items
            .last()
            .map_or(live.created_at_ms, |item| item.updated_at_ms);
        let turn = live.to_turn(&self.thread_id, TurnStatus::Running, None);
        let draft = ActiveDraft {
            thread_id: self.thread_id.clone(),
            turn_idx: live.turn_idx,
            turn_id: live.turn_id.clone(),
            epoch: live.epoch,
            updated_at_ms: now_ms,
            turn,
        };
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || store.write_active_draft(&draft))
            .await
            .map_err(|e| format!("thread_actor join error: {e}"))??;
        // Clear `dirty` ONLY after the SQLite write commits so a failed flush is retried.
        if let Some(live) = self.live_turn.as_mut() {
            live.dirty = false;
        }
        Ok(true)
    }

    async fn handle_settle_turn(
        &mut self,
        status: TurnStatus,
        completed_at_ms: i64,
    ) -> Result<Turn, String> {
        let Some(live) = self.live_turn.take() else {
            return Err(format!(
                "thread `{}` has no active turn to settle",
                self.thread_id
            ));
        };
        let settled_status = if status == TurnStatus::Running {
            TurnStatus::Completed
        } else {
            status
        };
        let turn = live.to_turn(&self.thread_id, settled_status, Some(completed_at_ms));
        let receipt = live.command_id.clone().map(|command_id| TurnReceipt {
            command_id,
            thread_id: self.thread_id.clone(),
            command_type: "turn.start".to_owned(),
            turn_idx: Some(turn.turn_idx),
            created_at_ms: live.created_at_ms,
            result_blob: Vec::new(),
        });

        let store = Arc::clone(&self.store);
        let turn_for_db = turn.clone();
        let commit_res = tokio::task::spawn_blocking(move || {
            store.commit_settled_turn(&turn_for_db, receipt.as_ref())
        })
        .await
        .map_err(|e| format!("thread_actor join error: {e}"));

        match commit_res {
            Ok(Ok(_bytes)) => {
                self.next_turn_idx = self.next_turn_idx.max(turn.turn_idx.saturating_add(1));
                let sequence = i64::try_from(self.next_turn_idx).unwrap_or(i64::MAX);
                self.broadcast(LiveFrame::TurnSettled {
                    thread_id: self.thread_id.clone(),
                    turn_idx: turn.turn_idx,
                    turn_id: turn.turn_id.clone(),
                    sequence,
                });
                Ok(turn)
            }
            Ok(Err(err)) => {
                // Restore in-RAM turn so crash recovery / retry can still observe it.
                self.live_turn = Some(live);
                Err(err)
            }
            Err(err) => {
                self.live_turn = Some(live);
                Err(err)
            }
        }
    }

    async fn handle_subscribe_sync(
        &mut self,
        have_turn_idx: Option<u64>,
    ) -> Result<SyncSubscription, String> {
        let store = Arc::clone(&self.store);
        let thread_id = self.thread_id.clone();
        let settled_turns =
            tokio::task::spawn_blocking(move || store.read_turns_after(&thread_id, have_turn_idx))
                .await
                .map_err(|e| format!("thread_actor join error: {e}"))??;

        let live_snapshot = self
            .live_turn
            .as_ref()
            .map(|live| live.snapshot_frames(&self.thread_id))
            .unwrap_or_default();

        let (tx, rx) = mpsc::channel(SUBSCRIBER_CHANNEL_CAP);
        self.subscribers.push(SubscriberEntry { tx });

        Ok(SyncSubscription {
            thread_id: self.thread_id.clone(),
            next_turn_idx: self.next_turn_idx,
            settled_turns,
            live_snapshot,
            live_rx: rx,
        })
    }

    async fn run(mut self, mut rx: mpsc::Receiver<ActorCommand>, draft_flush_interval: Duration) {
        let mut ticker = tokio::time::interval(draft_flush_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate first tick so the first flush happens ~interval after start.
        ticker.tick().await;

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Err(err) = self.flush_draft().await {
                        eprintln!("conn-engine thread_actor draft flush failed ({}): {err}", self.thread_id);
                    }
                }
                cmd = rx.recv() => {
                    let Some(cmd) = cmd else {
                        let _ = self.flush_draft().await;
                        return;
                    };
                    match cmd {
                        ActorCommand::StartTurn { input, reply } => {
                            let res = self.handle_start_turn(input).await;
                            let _ = reply.send(res);
                        }
                        ActorCommand::AppendDelta {
                            item_id,
                            run_id,
                            kind,
                            ordinal,
                            delta,
                            now_ms,
                            reply,
                        } => {
                            let res = self.handle_append_delta(item_id, run_id, kind, ordinal, delta, now_ms);
                            let _ = reply.send(res);
                        }
                        ActorCommand::ReplaceItem {
                            item_id,
                            run_id,
                            kind,
                            ordinal,
                            text,
                            status,
                            metadata_json,
                            now_ms,
                            reply,
                        } => {
                            let res = self.handle_replace_item(
                                item_id,
                                run_id,
                                kind,
                                ordinal,
                                text,
                                status,
                                metadata_json,
                                now_ms,
                            );
                            let _ = reply.send(res);
                        }
                        ActorCommand::SettleTurn { status, completed_at_ms, reply } => {
                            let res = self.handle_settle_turn(status, completed_at_ms).await;
                            let _ = reply.send(res);
                        }
                        ActorCommand::SubscribeSync { have_turn_idx, reply } => {
                            let res = self.handle_subscribe_sync(have_turn_idx).await;
                            let _ = reply.send(res);
                        }
                        ActorCommand::FlushDraftNow { reply } => {
                            let res = self.flush_draft().await;
                            let _ = reply.send(res);
                        }
                        ActorCommand::EvictIfIdle { reply } => {
                            self.subscribers.retain(|s| !s.tx.is_closed());
                            let idle = self.live_turn.is_none()
                                && self.subscribers.is_empty()
                                && rx.is_empty();
                            let _ = reply.send(idle);
                            if idle {
                                rx.close();
                                return;
                            }
                        }
                        ActorCommand::Shutdown { reply } => {
                            let _ = self.flush_draft().await;
                            let _ = reply.send(());
                            return;
                        }
                    }
                }
            }
        }
    }
}

struct ActorEntry {
    tx: mpsc::Sender<ActorCommand>,
    last_used: u64,
}

/// Registry of active per-thread [`ThreadActor`] tasks backed by one shared [`TurnStore`].
///
/// Spawns zero background tasks until a thread is actively touched, and evicts idle actors to
/// keep server RSS lean when no clients are connected.
pub struct ThreadActorHub {
    store: Arc<TurnStore>,
    draft_flush_interval: Duration,
    max_active_actors: usize,
    actors: Mutex<HashMap<String, ActorEntry>>,
    next_seq: AtomicU64,
}

impl std::fmt::Debug for ThreadActorHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThreadActorHub")
            .field("store", &self.store)
            .field("draft_flush_interval", &self.draft_flush_interval)
            .field("max_active_actors", &self.max_active_actors)
            .field("active_actors", &lock(&self.actors).len())
            .finish_non_exhaustive()
    }
}

impl ThreadActorHub {
    /// Creates a new hub backed by `store` using [`configured_draft_flush_interval`] (~3s default).
    #[must_use]
    pub fn new(store: Arc<TurnStore>) -> Self {
        Self::with_draft_flush_interval(store, configured_draft_flush_interval())
    }

    /// Creates a new hub with an explicit `active_draft` flush interval (useful for deterministic
    /// tests and benchmarks).
    #[must_use]
    pub fn with_draft_flush_interval(
        store: Arc<TurnStore>,
        draft_flush_interval: Duration,
    ) -> Self {
        Self {
            store,
            draft_flush_interval,
            max_active_actors: MAX_ACTIVE_ACTORS,
            actors: Mutex::new(HashMap::new()),
            next_seq: AtomicU64::new(1),
        }
    }

    #[cfg(test)]
    #[must_use]
    fn with_max_active_actors(mut self, max_active_actors: usize) -> Self {
        self.max_active_actors = max_active_actors.max(1);
        self
    }

    /// Returns the backing 4-table [`TurnStore`].
    #[must_use]
    pub fn store(&self) -> &Arc<TurnStore> {
        &self.store
    }

    /// Number of currently live actor tasks in memory.
    #[must_use]
    pub fn active_actor_count(&self) -> usize {
        lock(&self.actors).len()
    }

    async fn actor_for(&self, thread_id: &str) -> Result<mpsc::Sender<ActorCommand>, String> {
        {
            let mut map = lock(&self.actors);
            if let Some(entry) = map.get_mut(thread_id)
                && !entry.tx.is_closed()
            {
                entry.last_used = self.next_seq.fetch_add(1, Ordering::Relaxed);
                return Ok(entry.tx.clone());
            }
        }

        let store = Arc::clone(&self.store);
        let tid = thread_id.to_owned();
        let next_turn_idx = tokio::task::spawn_blocking(move || store.next_turn_idx(&tid))
            .await
            .map_err(|e| format!("thread_actor init join error: {e}"))??;

        let (spawned_tx, mut evict_candidates) = {
            let mut map = lock(&self.actors);
            if let Some(existing) = map.get_mut(thread_id)
                && !existing.tx.is_closed()
            {
                existing.last_used = self.next_seq.fetch_add(1, Ordering::Relaxed);
                return Ok(existing.tx.clone());
            }
            let (tx, rx) = mpsc::channel(ACTOR_COMMAND_CAP);
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            let actor = ThreadActor {
                thread_id: thread_id.to_owned(),
                store: Arc::clone(&self.store),
                next_turn_idx,
                next_epoch: seq,
                live_turn: None,
                subscribers: Vec::new(),
            };
            tokio::spawn(actor.run(rx, self.draft_flush_interval));
            map.insert(
                thread_id.to_owned(),
                ActorEntry {
                    tx: tx.clone(),
                    last_used: seq,
                },
            );

            let candidates = if map.len() > self.max_active_actors {
                map.iter()
                    .filter(|(k, _)| k.as_str() != thread_id)
                    .map(|(k, entry)| (k.clone(), entry.tx.clone(), entry.last_used))
                    .collect()
            } else {
                Vec::new()
            };
            (tx, candidates)
        };

        // Best-effort LRU eviction of idle actors to stay within `max_active_actors`.
        if !evict_candidates.is_empty() {
            evict_candidates.sort_by_key(|(_, _, last_used)| *last_used);
            for (cand_id, cand_tx, _) in evict_candidates {
                if lock(&self.actors).len() <= self.max_active_actors {
                    break;
                }
                let (reply_tx, reply_rx) = oneshot::channel();
                let evicted = match cand_tx
                    .send(ActorCommand::EvictIfIdle { reply: reply_tx })
                    .await
                {
                    Ok(()) => reply_rx.await.unwrap_or(true),
                    Err(_) => true,
                };
                if evicted {
                    let mut map = lock(&self.actors);
                    if map
                        .get(&cand_id)
                        .is_some_and(|entry| entry.tx.same_channel(&cand_tx))
                    {
                        map.remove(&cand_id);
                    }
                }
            }
        }

        Ok(spawned_tx)
    }

    async fn send_cmd(&self, thread_id: &str, mut cmd: ActorCommand) -> Result<(), String> {
        for attempt in 0..2 {
            let tx = self.actor_for(thread_id).await?;
            match tx.send(cmd).await {
                Ok(()) => return Ok(()),
                Err(mpsc::error::SendError(unsent)) if attempt == 0 => {
                    let mut map = lock(&self.actors);
                    if map
                        .get(thread_id)
                        .is_some_and(|entry| entry.tx.same_channel(&tx))
                    {
                        map.remove(thread_id);
                    }
                    drop(map);
                    cmd = unsent;
                }
                Err(_) => return Err(format!("thread actor `{thread_id}` stopped")),
            }
        }
        Err(format!("thread actor `{thread_id}` stopped"))
    }

    /// Starts a new turn on `thread_id`, enforcing `receipts` idempotency on `command_id`.
    pub async fn start_turn(
        &self,
        thread_id: &str,
        input: StartTurnInput,
    ) -> Result<StartTurnOutcome, String> {
        let (reply, rx) = oneshot::channel();
        self.send_cmd(thread_id, ActorCommand::StartTurn { input, reply })
            .await?;
        rx.await
            .map_err(|_| format!("thread actor `{thread_id}` dropped reply"))?
    }

    /// Appends a streaming UTF-8 text delta in RAM and fans it out to all subscribers (0 SQLite writes).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors canonical LiveFrame::Append fields"
    )]
    pub async fn append_delta(
        &self,
        thread_id: &str,
        item_id: impl Into<String>,
        run_id: Option<String>,
        kind: TurnItemKind,
        ordinal: Option<i64>,
        delta: impl Into<String>,
        now_ms: i64,
    ) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.send_cmd(
            thread_id,
            ActorCommand::AppendDelta {
                item_id: item_id.into(),
                run_id,
                kind,
                ordinal,
                delta: delta.into(),
                now_ms,
                reply,
            },
        )
        .await?;
        rx.await
            .map_err(|_| format!("thread actor `{thread_id}` dropped reply"))?
    }

    /// Replaces or creates an item in the active turn in RAM (0 SQLite writes).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors canonical TurnItem fields"
    )]
    pub async fn replace_item(
        &self,
        thread_id: &str,
        item_id: impl Into<String>,
        run_id: Option<String>,
        kind: TurnItemKind,
        ordinal: Option<i64>,
        text: impl Into<String>,
        status: TurnItemStatus,
        metadata_json: Option<Vec<u8>>,
        now_ms: i64,
    ) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.send_cmd(
            thread_id,
            ActorCommand::ReplaceItem {
                item_id: item_id.into(),
                run_id,
                kind,
                ordinal,
                text: text.into(),
                status,
                metadata_json,
                now_ms,
                reply,
            },
        )
        .await?;
        rx.await
            .map_err(|_| format!("thread actor `{thread_id}` dropped reply"))?
    }

    /// Settles the active turn into one immutable `postcard`+LZ4 blob in `turns`, clearing
    /// `active_draft` and notifying all subscribers via `LiveFrame::TurnSettled`.
    pub async fn settle_turn(
        &self,
        thread_id: &str,
        status: TurnStatus,
        completed_at_ms: i64,
    ) -> Result<Turn, String> {
        let (reply, rx) = oneshot::channel();
        self.send_cmd(
            thread_id,
            ActorCommand::SettleTurn {
                status,
                completed_at_ms,
                reply,
            },
        )
        .await?;
        rx.await
            .map_err(|_| format!("thread actor `{thread_id}` dropped reply"))?
    }

    /// Multi-device mid-turn sync (`{ thread_id, have_turn_idx }`): atomically returns all settled
    /// turns strictly after `have_turn_idx`, the exact in-RAM `LiveTurn` snapshot, and a live
    /// receiver positioned right after the snapshot's byte offsets.
    pub async fn subscribe_sync(
        &self,
        thread_id: &str,
        have_turn_idx: Option<u64>,
    ) -> Result<SyncSubscription, String> {
        let (reply, rx) = oneshot::channel();
        self.send_cmd(
            thread_id,
            ActorCommand::SubscribeSync {
                have_turn_idx,
                reply,
            },
        )
        .await?;
        rx.await
            .map_err(|_| format!("thread actor `{thread_id}` dropped reply"))?
    }

    /// Immediately flushes any dirty `active_draft` for `thread_id` to SQLite.
    pub async fn flush_draft_now(&self, thread_id: &str) -> Result<bool, String> {
        let (reply, rx) = oneshot::channel();
        self.send_cmd(thread_id, ActorCommand::FlushDraftNow { reply })
            .await?;
        rx.await
            .map_err(|_| format!("thread actor `{thread_id}` dropped reply"))?
    }

    /// Serves a contiguous `FetchTurns { before_turn_idx, limit }` snapshot straight from
    /// `TurnStore` (zero JSON parsing). Returns `Ok(None)` if `thread_id` has no stored turns yet.
    pub async fn fetch_turns(
        &self,
        thread_id: &str,
        before_turn_idx: Option<u64>,
        limit: u32,
    ) -> Result<Option<ThreadSnapshot>, String> {
        let store = Arc::clone(&self.store);
        let tid = thread_id.to_owned();
        let page = tokio::task::spawn_blocking(move || {
            store.read_turns_before(&tid, before_turn_idx, limit)
        })
        .await
        .map_err(|e| format!("thread_actor fetch_turns join error: {e}"))??;
        if page.total_turns == 0 {
            return Ok(None);
        }
        Ok(Some(ThreadSnapshot {
            thread_id: thread_id.to_owned(),
            snapshot_sequence: i64::try_from(page.total_turns).unwrap_or(i64::MAX),
            total_turns: page.total_turns,
            has_more_history: page.has_more,
            turns: page.turns,
        }))
    }

    /// Applies an official `conn_provider::ProviderEvent` onto the thread's active turn in RAM
    /// (preserving strict vendor CLI/SDK compliance with zero SQLite writes per token).
    pub async fn apply_provider_event(
        &self,
        thread_id: &str,
        event: &ProviderEvent,
        now_ms: i64,
    ) -> Result<(), String> {
        match event {
            ProviderEvent::MessageUpdated { message }
            | ProviderEvent::SpeechMessageUpdated { message } => {
                let kind = match message.role {
                    conn_contract::OrchestrationV2LatestVisibleMessageSummaryRole::User => {
                        TurnItemKind::UserMessage
                    }
                    conn_contract::OrchestrationV2LatestVisibleMessageSummaryRole::Assistant => {
                        TurnItemKind::AssistantMessage
                    }
                    conn_contract::OrchestrationV2LatestVisibleMessageSummaryRole::System => {
                        TurnItemKind::SystemNotice
                    }
                };
                let status = if message.streaming {
                    TurnItemStatus::Streaming
                } else {
                    TurnItemStatus::Completed
                };
                self.replace_item(
                    thread_id,
                    message.id.clone(),
                    message.run_id.clone(),
                    kind,
                    None,
                    message.text.clone(),
                    status,
                    None,
                    now_ms,
                )
                .await
            }
            ProviderEvent::TurnItemUpdated { turn_item }
            | ProviderEvent::SpeechItemUpdated { turn_item } => {
                let mut value = serde_json::to_value(turn_item).unwrap_or(serde_json::Value::Null);
                let item_id = value["id"].as_str().unwrap_or_default().to_owned();
                if item_id.is_empty() {
                    return Ok(());
                }
                let cold_fields = crate::tool_tiering::tier_turn_item_payload(&mut value);
                if !cold_fields.is_empty() {
                    let pack_day = crate::cold_pack::ColdPackStore::utc_day_from_ms(now_ms);
                    let store = Arc::clone(&self.store);
                    let tid = thread_id.to_owned();
                    let iid = item_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        store.store_cold_fields(&tid, &iid, &pack_day, now_ms, &cold_fields)
                    })
                    .await;
                }
                let item_type = value["type"].as_str().unwrap_or("other");
                let kind = TurnItemKind::from_item_type(item_type);
                let text = value["text"]
                    .as_str()
                    .or_else(|| value["summary"].as_str())
                    .or_else(|| value["title"].as_str())
                    .unwrap_or_default()
                    .to_owned();
                let status = match value["status"].as_str() {
                    Some("pending" | "running" | "streaming" | "waiting") => {
                        TurnItemStatus::Streaming
                    }
                    Some("failed" | "error") => TurnItemStatus::Failed,
                    Some("cancelled" | "interrupted") => TurnItemStatus::Cancelled,
                    _ => TurnItemStatus::Completed,
                };
                let ordinal = value["ordinal"].as_i64();
                let run_id = value["runId"].as_str().map(str::to_owned);
                let metadata_json = serde_json::to_vec(&value).ok();
                self.replace_item(
                    thread_id,
                    item_id,
                    run_id,
                    kind,
                    ordinal,
                    text,
                    status,
                    metadata_json,
                    now_ms,
                )
                .await
            }
            _ => Ok(()),
        }
    }

    /// Gracefully flushes all dirty `active_draft` rows and stops every active actor task.
    pub async fn shutdown(&self) {
        let entries: Vec<mpsc::Sender<ActorCommand>> = {
            let mut map = lock(&self.actors);
            map.drain().map(|(_, entry)| entry.tx).collect()
        };
        for tx in entries {
            let (reply, rx) = oneshot::channel();
            if tx.send(ActorCommand::Shutdown { reply }).await.is_ok() {
                let _ = rx.await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "conn-thread-actor-{label}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn lagged_subscriber_disconnects_on_full_channel() {
        let dir = TempDir::new("lagged");
        let store =
            Arc::new(TurnStore::open(&dir.path().join("turns.sqlite")).expect("open store"));
        let hub = ThreadActorHub::with_draft_flush_interval(store, Duration::from_secs(60));

        hub.start_turn(
            "t-lag",
            StartTurnInput {
                command_id: None,
                turn_id: "turn-0".to_owned(),
                user_item_id: None,
                user_text: None,
                now_ms: 1_000,
            },
        )
        .await
        .expect("start turn");

        let mut sub = hub.subscribe_sync("t-lag", None).await.expect("subscribe");

        // Overflow the subscriber's bounded queue without reading from `sub.live_rx`.
        // First append emits Begin + Append (2 frames), then SUBSCRIBER_CHANNEL_CAP more frames
        // guarantees overflow and clean disconnect instead of silent frame loss.
        for i in 0..=SUBSCRIBER_CHANNEL_CAP {
            hub.append_delta(
                "t-lag",
                "a-0",
                None,
                TurnItemKind::AssistantMessage,
                Some(1),
                format!("tok-{i} "),
                1_000 + i as i64,
            )
            .await
            .expect("append delta");
        }

        // Drain the buffered frames; the channel must now be closed (`None`) so the client resyncs.
        let mut drained = 0usize;
        while sub.live_rx.recv().await.is_some() {
            drained += 1;
            assert!(
                drained <= SUBSCRIBER_CHANNEL_CAP,
                "cannot receive more than channel capacity before disconnect"
            );
        }
        assert_eq!(
            drained, SUBSCRIBER_CHANNEL_CAP,
            "lagged subscriber must see buffered frames then EOF disconnect"
        );

        hub.shutdown().await;
    }

    #[tokio::test]
    async fn lru_eviction_skips_busy_actors_and_evicts_oldest_idle_actor() {
        let dir = TempDir::new("lru");
        let store =
            Arc::new(TurnStore::open(&dir.path().join("turns.sqlite")).expect("open store"));
        let hub = ThreadActorHub::with_draft_flush_interval(store, Duration::from_secs(60))
            .with_max_active_actors(2);

        // t1 is oldest AND busy (has an active in-progress turn).
        hub.start_turn(
            "t1",
            StartTurnInput {
                command_id: None,
                turn_id: "turn-t1".to_owned(),
                user_item_id: None,
                user_text: None,
                now_ms: 1_000,
            },
        )
        .await
        .expect("start t1 turn");
        hub.append_delta(
            "t1",
            "a-1",
            None,
            TurnItemKind::AssistantMessage,
            Some(1),
            "still-streaming",
            1_001,
        )
        .await
        .expect("append t1");

        // t2 is second oldest and idle (no active turn, no subscribers).
        let _ = hub.flush_draft_now("t2").await.expect("touch t2");
        assert_eq!(hub.active_actor_count(), 2);

        // Touching third exceeds max_active_actors=2: LRU scan must skip busy t1 and evict idle t2!
        let _ = hub.flush_draft_now("third").await.expect("touch third");
        assert_eq!(
            hub.active_actor_count(),
            2,
            "idle t2 must be evicted so active actor count stays at cap"
        );
        {
            let map = lock(&hub.actors);
            assert!(map.contains_key("t1"), "busy t1 must NOT be evicted");
            assert!(!map.contains_key("t2"), "oldest idle t2 must be evicted");
            assert!(
                map.contains_key("third"),
                "newly touched third must remain active"
            );
        }

        // Busy t1's live turn must still be intact and settle cleanly with its buffered delta.
        let settled = hub
            .settle_turn("t1", TurnStatus::Completed, 2_000)
            .await
            .expect("settle t1");
        assert_eq!(settled.items.len(), 1);
        assert_eq!(settled.items[0].text, "still-streaming");

        // `settle_turn("t1")` updated `t1`'s LRU timestamp after `third`, so `third` is now the
        // least-recently-used idle actor and must be evicted when `t4` is touched.
        let _ = hub.flush_draft_now("t4").await.expect("touch t4");
        assert_eq!(hub.active_actor_count(), 2);
        {
            let map = lock(&hub.actors);
            assert!(
                !map.contains_key("third"),
                "oldest idle third must be evicted first"
            );
            assert!(
                map.contains_key("t1"),
                "recently settled t1 must stay after third is evicted"
            );
            assert!(map.contains_key("t4"), "newly touched t4 must stay");
        }

        // Now `t1` is the oldest idle actor, so touching `t5` must evict `t1`.
        let _ = hub.flush_draft_now("t5").await.expect("touch t5");
        assert_eq!(hub.active_actor_count(), 2);
        {
            let map = lock(&hub.actors);
            assert!(
                !map.contains_key("t1"),
                "now-oldest idle t1 must be evicted"
            );
            assert!(map.contains_key("t4"), "more recently used t4 must stay");
            assert!(map.contains_key("t5"), "newly touched t5 must stay");
        }

        hub.shutdown().await;
    }
}
