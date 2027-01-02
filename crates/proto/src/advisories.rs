//! Matching locked packages against public vulnerability advisories on the node that runs Metrics.
//!
//! The node downloads whole public feeds, the same ones whatever the fleet has installed, and matches what the Hub asks about
//! in its own copy. So no package name or version leaves the fleet. A [`Query`] is answered and forgotten: the node keeps the
//! public catalog and no list of what is installed.

use std::{collections::BTreeSet, time::Duration};

use chrono::{DateTime, NaiveDate, Utc};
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

/// The most bytes of an [`Assessment`], under the default NATS payload limit of 1 MiB with the seal around it.
pub const ASSESSMENT_BYTES: usize = 600 * 1024;

/// A whole public source that the node keeps a copy of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Catalog {
    Composer,
    Npm,
    Cargo,
    /// Debian's own statements of its source packages, for each release apart.
    Debian,
    /// Canonical's, likewise.
    Ubuntu,
    /// The vulnerabilities that are known to be exploited. It is a signal apart: it names no version of a package.
    KnownExploited,
}

impl Catalog {
    pub const ALL: [Self; 6] = [
        Self::Composer,
        Self::Npm,
        Self::Cargo,
        Self::Debian,
        Self::Ubuntu,
        Self::KnownExploited,
    ];
}

impl From<Ecosystem> for Catalog {
    fn from(ecosystem: Ecosystem) -> Self {
        match ecosystem {
            Ecosystem::Composer => Self::Composer,
            Ecosystem::Npm => Self::Npm,
            Ecosystem::Cargo => Self::Cargo,
        }
    }
}

/// How the node's copy of one [`Catalog`] is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogState {
    pub catalog: Catalog,
    pub state: FeedState,
    /// The address of the whole source.
    pub source: String,
    /// The SHA-256 of what the copy is made from.
    pub revision: Option<String>,
    pub published_at: Option<DateTime<Utc>>,
    pub checked_at: Option<DateTime<Utc>>,
}

/// One version of a package as its publisher names it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Subject {
    pub catalog: Catalog,
    /// The release of the distribution, such as `24.04`. A distribution fixes each of them apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// For a distribution this is the source package.
    pub name: String,
    pub version: String,
    /// Advisories to rule on also when they do not affect this version.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub ids: BTreeSet<String>,
}

/// Asks what the node's catalogs say of each of `subjects`. Like a [`Query`] it is answered and forgotten. Without a subject the
/// answer says how the catalogs are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assess {
    pub subjects: Vec<Subject>,
    /// How many rulings the asker has of the same subjects and catalogs already.
    #[serde(default)]
    pub skip: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assessment {
    /// Every catalog, in order.
    pub catalogs: Vec<CatalogState>,
    /// For each subject whether its catalog has its release and can compare its version. Nothing is known of any other.
    pub comparable: Vec<bool>,
    /// In the order of the subjects, and for each of them by ID.
    pub rulings: Vec<Ruling>,
    /// Whether there are others after these.
    pub more: bool,
}

/// What one advisory says of one subject: each that affects it, and each that was asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ruling {
    /// The place of the subject in the question.
    pub subject: usize,
    pub id: String,
    pub verdict: Verdict,
    /// The lowest version above this one that the advisory names as fixed. `None` when it names none.
    pub fixed_version: Option<String>,
    /// What the advisory says of the package. `None` when the catalog does not have that.
    pub record: Option<Record>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Affected,
    NotAffected,
    /// Its publisher took it back.
    Withdrawn,
    /// The catalog no longer has it for this package.
    Unlisted,
    /// Its range or the version cannot be compared.
    Unknown,
}

/// What one advisory says of one package, as it is published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Other names of the very same advisory. Nothing else makes two of them one.
    pub aliases: BTreeSet<String>,
    /// The vulnerabilities that it is about, which can be several. Those are no aliases.
    pub upstream: BTreeSet<String>,
    pub database: Database,
    pub published_at: Option<DateTime<Utc>>,
    pub modified_at: Option<DateTime<Utc>>,
    pub withdrawn_at: Option<DateTime<Utc>>,
    /// `None` when nobody published one.
    pub severity: Option<Severity>,
    pub affected_ranges: Vec<AffectedRange>,
    /// The single versions that it names and that are in none of its ranges.
    pub affected_versions: Vec<String>,
    pub fixed_versions: Vec<String>,
    /// `None` says nothing: that it is not in the catalog does not mean that nobody exploits it.
    pub known_exploited: Option<KnownExploited>,
}

/// Versions from `introduced` up to, and without, `fixed`, or up to `last_affected` with it. Without either it has no end but its
/// `limits`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AffectedRange {
    pub introduced: Option<String>,
    pub fixed: Option<String>,
    pub last_affected: Option<String>,
    /// It has only versions below one of these, where `*` is above all. None of them is a fix. Without any it is not limited.
    #[serde(default)]
    pub limits: Vec<String>,
}

/// A severity in the words of who published it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Severity {
    pub basis: SeverityBasis,
    /// Such as `CVSS_V3`, `Debian` or `Ubuntu`.
    pub kind: String,
    /// A CVSS vector or a word, by `kind`.
    pub score: String,
}

/// Where a severity comes from, the preferred one first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeverityBasis {
    /// The vendor's, for this package in this release.
    Release,
    /// The vendor's, for all of its releases.
    Vendor,
    /// A published CVSS vector.
    Cvss,
    /// The word of the advisory database, where nobody published a vector.
    Database,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownExploited {
    pub cve: String,
    /// When it was added to the catalog.
    pub added_on: NaiveDate,
}
