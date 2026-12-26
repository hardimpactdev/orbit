//! The control stream, the first one of a connection.

use serde::{Deserialize, Serialize};

use crate::{Id, Principal, Refusal};

/// The first frame a client sends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// [`VERSION`](crate::VERSION).
    pub version: u16,
    /// Random, and the same for every connection of one running client. A new connection takes the place of an older one
    /// of the same session, which may not have noticed yet that its network is gone.
    pub session_id: Id,
    /// How the client proves who it is.
    pub auth: Auth,
}

/// How a client proves who it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Auth {
    /// With the certificate it presented in the TLS handshake.
    Certificate,
    /// With a ticket the Hub signed ([`ticket`](crate::ticket)).
    Ticket(Vec<u8>),
}

/// Whether the Hub is connected. A client holds its work for the Hub while it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HubPresence {
    /// The Hub is connected.
    Online {
        /// The directory's epoch.
        fleet_epoch: u64,
        /// The Hub's session: another one means that the Hub restarted.
        hub_session_id: Id,
    },
    /// The Hub is away.
    Offline,
}

/// What the bus lets the client in with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// The id of the bus server.
    pub bus_id: String,
    /// This connection's id. It stays the same until the connection ends.
    pub connection_id: Id,
    /// The client's session.
    pub session_id: Id,
    /// Who the client is.
    pub principal: Principal,
    /// Whether the Hub is connected.
    pub hub: HubPresence,
}

/// What the bus sends on the control stream. A client it does not let in, or no longer, reads the [`Refusal`] from the
/// connection's close reason, as `<code>: <message>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromBus {
    /// The client is in.
    Welcome(Welcome),
    /// The Hub came or went.
    Hub(HubPresence),
    /// A message was not published.
    PublishRefused {
        /// The message's subject.
        subject: String,
        /// Why.
        refusal: Refusal,
    },
}

/// What a client sends on the control stream after its [`Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromClient {
    /// Hands the payload to every subscriber of the subject that is connected now. Nothing answers it.
    Publish {
        /// The message's subject.
        subject: String,
    },
}
