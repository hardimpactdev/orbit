use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A Project's mailer policy for development Instances.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DevelopmentMail {
    /// Point the stock mailer at the fleet Mailpit.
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

/// The fleet mail-dev role's private SMTP listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct MailpitTarget {
    pub address: std::net::Ipv4Addr,
    pub port: u16,
}

impl MailpitTarget {
    /// Accept only the fixed SMTP port on a private WireGuard address.
    pub fn new(address: std::net::Ipv4Addr) -> Option<Self> {
        address.is_private().then_some(Self {
            address,
            port: crate::role_settings::DEFAULT_MAILPIT_SMTP_PORT,
        })
    }

    pub fn valid(self) -> bool {
        Self::new(self.address) == Some(self)
    }
}
