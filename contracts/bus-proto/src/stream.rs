//! Every stream but the control stream.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{
    Id, Principal, Refusal,
    directory::{Generation, Stamp},
};

/// The code a caller, and the bus for it, resets its half of a call's stream with to cancel the call.
pub const CANCELLED: u32 = 1;
/// The longest a call may take. No order of the Hub takes longer, however much it has to build or copy; a test there says so.
pub const LONGEST_CALL: Duration = Duration::from_hours(6);

/// What a client serves on a subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ServiceKind {
    /// Calls, with one answer each.
    Call,
    /// Live logs.
    Log,
}

/// The first frame of a stream a client opens. The ones that last ([`Open::Subscribe`], [`Open::Serve`] and
/// [`Open::WatchPresence`]) are answered with [`Answer::Opened`] first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Open {
    /// Every message from [`Answer::Opened`] on: [`Answer::Message`] and [`Answer::Missed`].
    Subscribe {
        /// A pattern of subjects.
        pattern: String,
    },
    /// Calls whoever serves the subject, with the payload: [`Answer::Reply`] or [`Answer::Refused`]. A caller that cancels
    /// the call resets its half of the stream with [`CANCELLED`], and the call ends where it is served. One that leaves in
    /// any other way gets no answer, and the work goes on.
    Call {
        /// The subject.
        subject: String,
        /// How long the bus waits for the answer, at most [`LONGEST_CALL`]. The call is cancelled then.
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
    /// Every node that is online, then [`Answer::Done`], then each change: [`Answer::Presence`].
    WatchPresence,
    /// Continues the connection with the newer ticket in the payload: [`Answer::Done`].
    RefreshTicket,
    /// Hands over the directory's next version, an [`Update`](crate::directory::Update) in the payload. The Hub only:
    /// [`Answer::Directory`] once it counts and everybody it revokes is cut off, or [`Answer::Resync`].
    SyncDirectory {
        /// The stamp of the version that results.
        stamp: Stamp,
    },
    /// Asks for a [`Report`](crate::inspect::Report), the payload of [`Answer::Reply`]. The Hub and the bus itself only.
    Inspect,
}

/// The first frame of a stream the bus opens to a client that serves the subject. The payload is the caller's. The
/// client answers like the bus answers [`Open::Call`] or [`Open::Log`]. When the bus resets its half with [`CANCELLED`], the
/// work ends. When its half ends in any other way the caller left: a log ends, and a call goes on without it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incoming {
    /// The number the client gave its [`Open::Serve`].
    pub service: u32,
    /// The subject.
    pub subject: String,
    /// Who calls. The bus checked it.
    pub from: Principal,
    /// Which of the caller's credentials it came in with. They may be void by the time the request is acted on.
    pub generation: Generation,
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
