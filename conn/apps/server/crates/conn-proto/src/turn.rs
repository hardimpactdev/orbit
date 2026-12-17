//! Canonical turn, turn-item, snapshot, and live-streaming frame models.

use serde::{Deserialize, Serialize};

/// Lifecycle state of a canonical [`Turn`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TurnStatus {
    Running,
    Completed,
    Interrupted,
    Failed,
}

/// Canonical kind of a [`TurnItem`] within a [`Turn`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TurnItemKind {
    UserMessage,
    AssistantMessage,
    Reasoning,
    ToolCall {
        tool_name: String,
        call_id: Option<String>,
    },
    ToolResult {
        tool_name: String,
        call_id: Option<String>,
        is_error: bool,
    },
    Plan,
    SystemNotice,
    Other(String),
}

impl TurnItemKind {
    /// Maps a legacy wire `itemType` string onto [`TurnItemKind`].
    #[must_use]
    pub fn from_item_type(item_type: &str) -> Self {
        match item_type {
            "userMessage" | "user_message" | "user" => Self::UserMessage,
            "assistantMessage" | "assistant_message" | "assistant" => Self::AssistantMessage,
            "reasoning" | "thinking" => Self::Reasoning,
            "plan" => Self::Plan,
            "system" | "systemNotice" => Self::SystemNotice,
            other => Self::Other(other.to_owned()),
        }
    }

    /// Returns the legacy wire `itemType` string for compatibility bridges.
    #[must_use]
    pub fn as_item_type(&self) -> &str {
        match self {
            Self::UserMessage => "userMessage",
            Self::AssistantMessage => "assistantMessage",
            Self::Reasoning => "reasoning",
            Self::ToolCall { .. } => "toolCall",
            Self::ToolResult { .. } => "toolResult",
            Self::Plan => "plan",
            Self::SystemNotice => "systemNotice",
            Self::Other(other) => other.as_str(),
        }
    }
}

/// Lifecycle state of an individual [`TurnItem`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TurnItemStatus {
    Streaming,
    Completed,
    Failed,
    Cancelled,
}

/// One canonical item inside a [`Turn`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnItem {
    pub id: String,
    pub turn_id: Option<String>,
    pub run_id: Option<String>,
    pub ordinal: Option<i64>,
    pub kind: TurnItemKind,
    pub status: TurnItemStatus,
    pub text: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    /// Optional raw UTF-8 JSON bytes for provider/tool-specific metadata so text/reasoning hot
    /// paths stay free of JSON DOM allocations.
    pub metadata_json: Option<Vec<u8>>,
}

/// One canonical immutable or in-progress turn of a thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub turn_idx: u64,
    pub turn_id: String,
    pub thread_id: String,
    pub status: TurnStatus,
    pub created_at_ms: i64,
    pub completed_at_ms: Option<i64>,
    pub items: Vec<TurnItem>,
}

/// Canonical binary thread snapshot sent over v3 / QUIC bulk streams.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSnapshot {
    pub thread_id: String,
    pub snapshot_sequence: i64,
    pub total_turns: u64,
    pub has_more_history: bool,
    pub turns: Vec<Turn>,
}

/// Contiguous slice of turns returned for pagination or incremental catch-up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnBatch {
    pub thread_id: String,
    pub sequence: i64,
    pub turns: Vec<Turn>,
    pub has_more: bool,
}

/// Ephemeral low-latency live streaming frame (`Stream 1: Realtime` on QUIC, native binary on WS v3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LiveFrame {
    /// Signals the start of a new streaming item.
    Begin {
        thread_id: String,
        item_id: String,
        run_id: Option<String>,
        kind: TurnItemKind,
        ordinal: Option<i64>,
        epoch: u64,
        created_at_ms: i64,
    },
    /// Appends a UTF-8 delta at `offset` for `(item_id, epoch)`.
    Append {
        thread_id: String,
        item_id: String,
        run_id: Option<String>,
        kind: TurnItemKind,
        epoch: u64,
        offset: u64,
        delta: String,
    },
    /// Replaces the full text of a live item (initial join, reopen, or non-prefix rewrite).
    Replace {
        thread_id: String,
        item_id: String,
        run_id: Option<String>,
        kind: TurnItemKind,
        ordinal: Option<i64>,
        epoch: u64,
        text: String,
        /// Optional raw JSON item shell for v2 reducer compatibility.
        item_shell_json: Option<Vec<u8>>,
    },
    /// Clears a single live item or all live items for `thread_id`.
    Clear {
        thread_id: String,
        item_id: Option<String>,
        epoch: u64,
    },
    /// Signals that a turn has durably settled and its live overlay can be retired.
    TurnSettled {
        thread_id: String,
        turn_idx: u64,
        turn_id: String,
        sequence: i64,
    },
}
