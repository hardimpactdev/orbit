//! Meeting at a relay. Both ends of a peer transfer dial out to it, prove who they are and present the ticket. The relay
//! joins the two connections of one ticket and copies bytes; the ends then run their own mutual TLS through it, so the
//! relay carries only ciphertext.

use std::net::SocketAddr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::identity::{Identity, Principal};
use crate::net::{BoxIo, HANDSHAKE, dial, receive, send};
use crate::{Error, ticket::Verified};

/// How long the relay keeps a destination waiting for its source.
pub const MEET: Duration = Duration::from_secs(20);

/// Which end of the ticket a connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// The ticket's source, which waits until a destination arrives.
    Source,
    Dest,
}

/// What an end tells the relay first.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Join {
    pub ticket: String,
    pub side: Side,
}

/// What the relay answers. Every byte after [`Reply::Joined`] is the other end's.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Joined,
    Refused { code: String, message: String },
}

/// Joins the transfer of `ticket` at `relay` and answers the stream to the other end. The source waits up to `wait` for
/// a destination.
///
/// # Errors
/// [`Error::Transport`], or the relay's refusal.
pub async fn join(
    relay: SocketAddr,
    ticket: &Verified,
    side: Side,
    identity: &Identity,
    wait: Duration,
) -> Result<BoxIo, Error> {
    let mut io = dial(relay, &Principal::Relay, identity).await?;
    send(
        &mut *io,
        &Join {
            ticket: ticket.text().to_owned(),
            side,
        },
    )
    .await?;
    match receive(&mut *io, wait + HANDSHAKE).await? {
        Reply::Joined => Ok(io),
        Reply::Refused { code, message } => Err(Error::Refused { code, message }),
    }
}
