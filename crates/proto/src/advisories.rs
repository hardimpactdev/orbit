//! Matching locked packages against public vulnerability advisories on the node that runs Metrics.
//!
//! The node downloads whole public feeds, the same ones whatever the fleet has installed, and matches what the Hub asks about
//! in its own copy. So no package name or version leaves the fleet. A [`Query`] is answered and forgotten: the node keeps the
//! public catalog and no list of what is installed.

use std::{collections::BTreeSet, time::Duration};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::dependencies::{Ecosystem, Package};

/// How long the Hub waits for an answer.
pub const TIMEOUT: Duration = Duration::from_secs(20);

/// The most bytes of packages in one [`Query`]. It leaves room for the seal around it, and for the answer, under the default
/// NATS payload limit of 1 MiB.
pub const PAGE_BYTES: usize = 128 * 1024;

/// Which advisories name these packages. Each comes from the public registry of its ecosystem: a feed covers no other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    pub packages: Vec<Package>,
}

/// What the node's catalog says about the packages of a [`Query`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    /// The feed of every ecosystem that the query names, in order.
    pub feeds: Vec<Feed>,
    /// One for each package, in the order of the query.
    pub packages: Vec<Match>,
}

/// What is known of one locked package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Match {
    /// The advisories that affect the locked version. Empty only when a current feed has none. `None` when that is unknown: the
    /// version cannot be compared, the feed is missing, or a stale feed has none.
    pub advisory_ids: Option<BTreeSet<String>>,
    /// The newest stable release above the locked one that the feed names as a fix and no advisory affects. `None` when the
    /// feed names none, which does not say that the locked one is the latest.
    pub update: Option<String>,
}

/// Asks the node to check its feeds when that is due. It starts in the background, and the answer is how they are now. The
/// call says nothing about what is installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refresh {}

/// The node's copy of one public feed, and where it comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Feed {
    pub ecosystem: Ecosystem,
    pub state: FeedState,
    /// The address of the whole feed.
    pub source: String,
    /// The SHA-256 of the archive that the copy is made from.
    pub revision: Option<String>,
    /// When the publisher last changed it.
    pub published_at: Option<DateTime<Utc>>,
    /// When the node last confirmed that the copy is the published one.
    pub checked_at: Option<DateTime<Utc>>,
    /// The databases whose advisories are in it.
    pub databases: Vec<Database>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedState {
    /// The copy was confirmed in time, and the last check did not fail.
    Current,
    /// The last good copy, which a failed or overdue check left in place.
    Stale,
    /// There is no copy.
    Missing,
}

/// An advisory database, credited as its licence asks.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Database {
    pub name: String,
    /// The SPDX identifier. `None` for a database that Orbit does not know.
    pub licence: Option<String>,
    pub url: Option<String>,
}
