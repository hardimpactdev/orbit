//! Every stream but the control stream.

use serde::{Deserialize, Serialize};

use crate::{Id, Principal, Refusal, directory::Stamp};

/// Which writer of a retained document is newer. Each writer that takes over gets a higher one, so a write that an
/// earlier writer sent late never replaces what the newer one wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Generation {
    /// The directory's epoch the writer knows.
    pub fleet_epoch: u64,
    /// Grows within an epoch.
    pub writer: u64,
}

impl Generation {
    /// A generation.
    #[must_use]
    pub const fn new(fleet_epoch: u64, writer: u64) -> Self {
        Self {
            fleet_epoch,
            writer,
        }
    }
}

/// What a client serves on a subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ServiceKind {
    /// Calls, with one answer each.
    Call,
    /// Live logs.
    Log,
}

/// The first frame of a stream a client opens. The ones that last ([`Open::Subscribe`], [`Open::Serve`],
/// [`Open::WatchRetained`] and [`Open::WatchPresence`]) are answered with [`Answer::Opened`] first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Open {
    /// Every message from [`Answer::Opened`] on: [`Answer::Message`] and [`Answer::Missed`].
    Subscribe {
        /// A pattern of subjects.
        pattern: String,
    },
    /// Calls whoever serves the subject, with the payload: [`Answer::Reply`] or [`Answer::Refused`].
    Call {
        /// The subject.
        subject: String,
        /// How long the bus waits for the answer.
        timeout_ms: u32,
    },
    /// Opens a live log at whoever serves the subject: [`Answer::Chunk`]s until [`Answer::Done`] or
    /// [`Answer::Refused`]. A reader that is slow slows the log's source down.
    Log {
        /// The subject.
        subject: String,
    },
    /// Serves calls, or logs, until the stream ends. Of several clients that serve a subject the newest one gets them.
    Serve {
        /// The client's own number for it, which each [`Incoming`] repeats.
        service: u32,
        /// A pattern of subjects.
        pattern: String,
        /// What it serves there.
        kind: ServiceKind,
    },
    /// Writes the payload as the document's last value: [`Answer::Done`] or [`Answer::Fenced`].
    PutRetained {
        /// The document's subject.
        key: String,
        /// The writer's.
        generation: Generation,
    },
    /// Removes a document: [`Answer::Done`] or [`Answer::Fenced`].
    DeleteRetained {
        /// The document's subject.
        key: String,
        /// The writer's.
        generation: Generation,
    },
    /// Reads a document: [`Answer::Document`] or [`Answer::Absent`].
    GetRetained {
        /// The document's subject.
        key: String,
    },
    /// Reads every matching document, then [`Answer::Done`], then each new value. Between two reads only a document's
    /// last value counts.
    WatchRetained {
        /// A pattern of subjects.
        pattern: String,
    },
    /// Every node that is online, then [`Answer::Done`], then each change: [`Answer::Presence`].
    WatchPresence,
    /// Continues the connection with the newer ticket in the payload: [`Answer::Done`].
    RefreshTicket,
    /// Hands over the directory's next version, an [`Update`](crate::directory::Update) in the payload. The Hub only:
    /// [`Answer::Directory`] once it is on disk and everybody it revokes is cut off, or [`Answer::Resync`].
    SyncDirectory {
        /// The stamp of the version that results.
        stamp: Stamp,
    },
    /// Asks for a [`Report`](crate::inspect::Report), the payload of [`Answer::Reply`]. The Hub and the bus itself only.
    Inspect,
}

/// The first frame of a stream the bus opens to a client that serves the subject. The payload is the caller's. The
/// client answers like the bus answers [`Open::Call`] or [`Open::Log`]. The stream's end means the caller left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incoming {
    /// The number the client gave its [`Open::Serve`].
    pub service: u32,
    /// The subject.
    pub subject: String,
    /// Who calls. The bus checked it.
    pub from: Principal,
    /// What the caller opened.
    pub kind: ServiceKind,
}

/// What comes back on a stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    /// The stream stays open and more follows.
    Opened,
    /// It is done, or everything that existed was sent.
    Done,
    /// It is not done.
    Refused(Refusal),
    /// The payload is a message.
    Message {
        /// Its subject.
        subject: String,
        /// Who published it. The bus checked it.
        from: Principal,
    },
    /// Messages the subscriber was too slow for are lost.
    Missed {
        /// How many.
        messages: u64,
    },
    /// The payload answers the call.
    Reply,
    /// The payload is the next part of a log.
    Chunk,
    /// The payload is a document's last value.
    Document {
        /// Its subject.
        key: String,
        /// Its writer's.
        generation: Generation,
    },
    /// The document does not exist, or no longer.
    Absent {
        /// Its subject.
        key: String,
    },
    /// A newer writer owns the document. Nothing was written.
    Fenced {
        /// The newer writer's.
        current: Generation,
    },
    /// A node came, or was away for longer than the grace time.
    Presence {
        /// The node's id.
        node: String,
        /// The newest connection; none when the node is offline.
        connection_id: Option<Id>,
    },
    /// The directory the bus now holds.
    Directory(Stamp),
    /// The changes do not follow the version the bus holds. The Hub sends the whole directory.
    Resync {
        /// The version the bus holds.
        have: Option<Stamp>,
    },
}
