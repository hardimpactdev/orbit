//! A development replica generation belongs to exactly one Operation. No paths or device names
//! come from clients. Incus websocket capabilities travel sealed to the receiving node.
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::nested_fleet::NestedFleet;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Plan {
    pub generation: Uuid,
    pub source: String,
    pub destination: String,
    pub instance_id: u64,
    pub snapshot: String,
    pub source_ip: Ipv4Addr,
    pub destination_ip: Option<Ipv4Addr>,
    pub port: u16,
    pub nested: Option<NestedFleet>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    Container,
    Inner,
}

impl Plan {
    pub fn parts(&self) -> impl Iterator<Item = Part> {
        std::iter::once(Part::Container).chain(self.nested.as_ref().map(|_| Part::Inner))
    }
}

/// A digest of each snapshot's Incus identity and metadata, not just its mutable name.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Identity {
    pub container: String,
    pub inner: Option<String>,
}

impl Identity {
    #[must_use]
    pub fn complete(&self, nested: bool) -> bool {
        let digest = |v: &str| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit());
        digest(&self.container)
            && self.inner.is_some() == nested
            && self.inner.as_deref().is_none_or(digest)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Verified {
    pub generation: Uuid,
    pub identity: Identity,
}

#[must_use]
pub fn container(generation: Uuid) -> String {
    format!("replica-{}-build", generation.simple())
}

#[must_use]
pub fn volume(generation: Uuid) -> String {
    format!("inner-{}", generation.simple())
}

impl Verified {
    #[must_use]
    pub fn container(&self) -> String {
        container(self.generation)
    }

    #[must_use]
    pub fn volume(&self) -> String {
        volume(self.generation)
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Offer {
    pub operation: String,
    pub sealed: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Step {
    Probe,
    Inspect,
    Offer {
        part: Part,
        recipient: String,
        expected: Identity,
    },
    Pull {
        part: Part,
        offer: Offer,
    },
    Finish {
        part: Part,
        operation: String,
    },

    Verify,
    Retire {
        verified: Verified,
    },
    Cleanup {
        staging: bool,
    },
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Order {
    pub plan: Plan,
    pub action: Step,
}

impl Order {
    #[must_use]
    pub fn node(&self) -> &str {
        match self.action {
            Step::Probe
            | Step::Pull { .. }
            | Step::Verify
            | Step::Cleanup { staging: false }
            | Step::Retire { .. } => &self.plan.destination,
            _ => &self.plan.source,
        }
    }
}
