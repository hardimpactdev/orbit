use std::{
    fmt,
    net::{Ipv4Addr, SocketAddrV4},
    str::FromStr,
};

use serde::{Deserialize, Serialize};

/// The fleet Mailpit's SMTP port on its holder's WireGuard address.
pub const MAILPIT_SMTP_PORT: u16 = 1025;
/// Where the fleet Mailpit's web UI listens on its holder, behind the Route `mailpit.<suffix>`: a loopback address of its
/// own. A node's own Mailpit from before the fleet one listens on `127.0.0.1`, on whatever port its node was given, and
/// may still run beside it.
pub const MAILPIT_UI: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 2), 8026);

/// Where development mail goes: a Mailpit's SMTP listener. The Gateway sends the active `mail-dev` holder's WireGuard
/// address; the node keeps the last one it switched to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct MailTarget {
    pub address: Ipv4Addr,
    pub port: u16,
}

impl fmt::Display for MailTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.address, self.port)
    }
}

/// A Project's mailer policy for development Instances.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DevelopmentMail {
    /// Point the stock mailer at the fleet's Mailpit.
    #[default]
    Mailpit,
    /// Keep the Project's mailer as written.
    Project,
}

impl DevelopmentMail {
    /// The stored Project setting and its wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mailpit => "mailpit",
            Self::Project => "project",
        }
    }
}

impl FromStr for DevelopmentMail {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "mailpit" => Ok(Self::Mailpit),
            "project" => Ok(Self::Project),
            _ => Err("must be mailpit or project".into()),
        }
    }
}
