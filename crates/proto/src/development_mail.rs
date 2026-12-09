use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A Project's mailer policy for development Instances.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DevelopmentMail {
    /// Point the stock mailer at the node's Mailpit.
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
