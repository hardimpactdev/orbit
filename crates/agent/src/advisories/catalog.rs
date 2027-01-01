//! The catalog of one ecosystem: what its public feed says about each package, in one file.
//!
//! The first line says where the copy comes from ([`Header`]). Every other line is one package: its name as a JSON string, a
//! tab, and its [`Record`]s. A match reads the file once and decodes only the lines of the packages it asks for.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::File,
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    path::Path,
};

use chrono::{DateTime, Utc};
use orbit_proto::{
    advisories::{Database, Match},
    dependencies::{Ecosystem, Package},
};
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use super::version::Version;

/// A file in another form is no catalog, and the feed is read again.
const FORMAT: u32 = 3;
/// The largest record so far has 1.2 MB.
const MAX_RECORD: u64 = 16 * 1024 * 1024;
/// The records of all of npm have 0.4 GB.
const MAX_TOTAL: u64 = 8 * 1024 * 1024 * 1024;

/// The archive that a catalog is made from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Origin {
    pub source: String,
    /// What the server at `source` calls this version of the archive, to ask it for a newer one only.
    pub etag: Option<String>,
    pub revision: String,
    pub published_at: Option<DateTime<Utc>>,
}

/// Where a catalog comes from, and what is in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Header {
    pub format: u32,
    #[serde(flatten)]
    pub origin: Origin,
    pub databases: Vec<Database>,
}

/// What one advisory says about one package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    id: String,
    /// `None` for a range that is not one of versions, such as of commits. It can hold a version all the same.
    ranges: Vec<Option<Vec<Event>>>,
    versions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Event {
    Introduced(String),
    Fixed(String),
    LastAffected(String),
    Limit(String),
}

/// An advisory as the feed has it, in the OSV format. What is not read here is not kept.
#[derive(Deserialize)]
struct Advisory {
    id: String,
    withdrawn: Option<String>,
    #[serde(default)]
    affected: Vec<Affected>,
}

#[derive(Deserialize)]
struct Affected {
    package: Option<Identity>,
    #[serde(default)]
    ranges: Vec<Range>,
    #[serde(default)]
    versions: Vec<String>,
}

#[derive(Deserialize)]
struct Identity {
    ecosystem: String,
    name: String,
}

#[derive(Deserialize)]
struct Range {
    r#type: String,
    /// Another type than one of versions can have them in any form, or none.
    events: Option<Vec<serde_json::Value>>,
}

impl Range {
    /// The events of a range of versions, and `None` for any other range.
    ///
    /// The format has every range of versions begin somewhere. Without that nothing would be in it, and every version look clean, so
    /// the record is not complete.
    fn ordered(self) -> io::Result<Option<Vec<Event>>> {
        if !matches!(self.r#type.as_str(), "SEMVER" | "ECOSYSTEM") {
            return Ok(None);
        }
        let events = self.events.unwrap_or_default().into_iter();
        let events: Vec<Event> = events
            .map(serde_json::from_value)
            .collect::<Result<_, _>>()?;
        if !events
            .iter()
            .any(|event| matches!(event, Event::Introduced(_)))
        {
            return Err(io::Error::other("a range of versions has no beginning"));
        }
        Ok(Some(events))
    }
}

/// The name of the ecosystem in the feed.
pub(super) const fn osv_name(ecosystem: Ecosystem) -> &'static str {
    match ecosystem {
        Ecosystem::Composer => "Packagist",
        Ecosystem::Npm => "npm",
        Ecosystem::Cargo => "crates.io",
    }
}

/// The name that the lines of a catalog start with. Advisories write names in other ways than lockfiles where the registry takes
/// both for the same package: Packagist and crates.io ignore case, and crates.io takes `_` for `-`.
fn key(ecosystem: Ecosystem, name: &str) -> io::Result<String> {
    Ok(match ecosystem {
        Ecosystem::Composer => serde_json::to_string(&name.to_ascii_lowercase())?,
        Ecosystem::Npm => serde_json::to_string(name)?,
        Ecosystem::Cargo => serde_json::to_string(&name.to_ascii_lowercase().replace('_', "-"))?,
    })
}

/// The databases in the feeds of the three ecosystems, by the start of their advisory IDs. <https://google.github.io/osv.dev/data/>
fn database(id: &str) -> Database {
    let prefix = id.split('-').next().unwrap_or(id);
    let (name, licence, url) = match prefix {
        "GHSA" => (
            "GitHub Advisory Database",
            "CC-BY-4.0",
            "https://github.com/github/advisory-database",
        ),
        "RUSTSEC" => (
            "RustSec Advisory Database",
            "CC0-1.0",
            "https://github.com/rustsec/advisory-db",
        ),
        "MAL" => (
            "OpenSSF Malicious Packages",
            "Apache-2.0",
            "https://github.com/ossf/malicious-packages",
        ),
        "DRUPAL" => (
            "Drupal Advisory Database",
            "MIT",
            "https://github.com/DrupalSecurityTeam/drupal-advisory-database",
        ),
        "GSD" => (
            "Global Security Database",
            "CC0-1.0",
            "https://github.com/cloudsecurityalliance/gsd-database",
        ),
        "EEF" => (
            "Erlang Ecosystem Foundation CNA",
            "CC-BY-4.0",
            "https://cna.erlef.org",
        ),
        other => {
            return Database {
                name: other.to_owned(),
                licence: None,
                url: None,
            };
        }
    };
    Database {
        name: name.to_owned(),
        licence: Some(licence.to_owned()),
        url: Some(url.to_owned()),
    }
}

/// Makes the catalog of `ecosystem` from the whole `archive` of its feed. An archive with a part that cannot be read, or
/// without any advisory, makes none: what is missing from a catalog would look clean.
pub(super) fn import(ecosystem: Ecosystem, archive: File, origin: Origin) -> io::Result<Vec<u8>> {
    let mut archive = ZipArchive::new(BufReader::new(archive))?;
    let mut packages: BTreeMap<String, Vec<Record>> = BTreeMap::new();
    let mut databases = BTreeSet::new();
    let mut total = 0;
    let mut bytes = Vec::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        if entry.is_dir() {
            continue;
        }
        bytes.clear();
        entry.take(MAX_RECORD + 1).read_to_end(&mut bytes)?;
        let size = bytes.len() as u64;
        total += size;
        if size > MAX_RECORD || total > MAX_TOTAL {
            return Err(io::Error::other("the feed is larger than expected"));
        }
        let advisory: Advisory = serde_json::from_slice(&bytes)?;
        if advisory.withdrawn.is_some() {
            continue;
        }
        for affected in advisory.affected {
            let Some(package) = affected.package else {
                continue;
            };
            // `Packagist:https://packages.drupal.org/8` is Packagist's, from another repository.
            let named = package.ecosystem.split(':').next();
            if named != Some(osv_name(ecosystem)) {
                continue;
            }
            let ranges = affected
                .ranges
                .into_iter()
                .map(Range::ordered)
                .collect::<io::Result<_>>()?;
            databases.insert(database(&advisory.id));
            packages
                .entry(key(ecosystem, &package.name)?)
                .or_default()
                .push(Record {
                    id: advisory.id.clone(),
                    ranges,
                    versions: affected.versions,
                });
        }
    }
    if packages.is_empty() {
        return Err(io::Error::other("the feed has no advisory"));
    }
    let header = Header {
        format: FORMAT,
        origin,
        databases: databases.into_iter().collect(),
    };
    let mut lines = serde_json::to_vec(&header)?;
    lines.push(b'\n');
    for (name, records) in packages {
        write!(lines, "{name}\t")?;
        serde_json::to_writer(&mut lines, &records)?;
        lines.push(b'\n');
    }
    Ok(lines)
}

/// The catalog in the file at `path`, open at its first package. `None` without one in this form that came from `source`.
pub(super) fn open(path: &Path, source: &str) -> io::Result<Option<(Header, BufReader<File>)>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut lines = BufReader::with_capacity(256 * 1024, file);
    let mut first = Vec::new();
    lines.read_until(b'\n', &mut first)?;
    let header = serde_json::from_slice::<Header>(&first).ok();
    Ok(header
        .filter(|header| header.format == FORMAT && header.origin.source == source)
        .map(|header| (header, lines)))
}

/// What `catalog` says about each of `packages`, which are all of `ecosystem`, had it been checked just now.
pub(super) fn matches(
    ecosystem: Ecosystem,
    mut catalog: BufReader<File>,
    packages: &[&Package],
) -> io::Result<Vec<Match>> {
    let mut found = vec![Match::default(); packages.len()];
    let mut wanted: HashMap<Vec<u8>, Vec<(usize, Version)>> = HashMap::new();
    for (index, package) in packages.iter().enumerate() {
        if let Some(version) = Version::parse(ecosystem, &package.version) {
            // A package that no line names has no advisory.
            found[index].advisory_ids = Some(BTreeSet::new());
            let name = key(ecosystem, &package.name)?.into_bytes();
            wanted.entry(name).or_default().push((index, version));
        }
    }
    let mut line = Vec::new();
    while !wanted.is_empty() {
        line.clear();
        if catalog.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        // JSON escapes a tab, so the first one ends the name.
        let Some(end) = line.iter().position(|byte| *byte == b'\t') else {
            return Err(io::Error::other("a line of the catalog has no package"));
        };
        let Some(versions) = wanted.remove(&line[..end]) else {
            continue;
        };
        let records: Vec<Record> = serde_json::from_slice(&line[end + 1..])?;
        judge(ecosystem, &records, versions.into_iter(), &mut found);
    }
    Ok(found)
}

/// A record whose versions are ready to be compared. `None` stands for a range that cannot be.
struct Parsed<'a> {
    id: &'a str,
    ranges: Vec<Option<Bounds>>,
    versions: HashSet<Version>,
    /// Whether the feed lists versions. Without a range it then has all of them.
    listed: bool,
}

struct Bounds {
    /// In the order of their versions.
    bounds: Vec<(Version, Bound)>,
    /// A version is below one of these, if there are any. `None` is above every version.
    limits: Vec<Option<Version>>,
}

#[derive(Clone, Copy)]
enum Bound {
    Introduced,
    Fixed,
    LastAffected,
}

/// What the `records` of one package say about its `versions`, each with where the answer goes.
fn judge(
    ecosystem: Ecosystem,
    records: &[Record],
    versions: impl Iterator<Item = (usize, Version)>,
    found: &mut [Match],
) {
    let parsed: Vec<_> = records
        .iter()
        .map(|record| record.parse(ecosystem))
        .collect();
    let clean = |version: &Version| {
        parsed
            .iter()
            .all(|record| record.affects(version) == Some(false))
    };
    // The newest first.
    let mut fixes: Vec<_> = records
        .iter()
        .flat_map(|record| record.ranges.iter().flatten().flatten())
        .filter_map(|event| match event {
            Event::Fixed(raw) => Some((Version::parse(ecosystem, raw)?, raw)),
            _ => None,
        })
        .filter(|(version, raw)| version.stable(raw))
        .collect();
    fixes.sort_by(|a, b| b.cmp(a));
    fixes.dedup_by(|(a, _), (b, _)| a == b);
    let newest = fixes.into_iter().find(|(version, _)| clean(version));
    for (index, version) in versions {
        let mut ids = BTreeSet::new();
        let mut unknown = false;
        for record in &parsed {
            match record.affects(&version) {
                Some(true) => {
                    ids.insert(record.id.to_owned());
                }
                Some(false) => {}
                None => unknown = true,
            }
        }
        found[index] = Match {
            // An advisory that cannot be decided may affect it, so no match is no clean result then.
            advisory_ids: (!unknown || !ids.is_empty()).then_some(ids),
            update: newest
                .as_ref()
                .filter(|(newest, _)| *newest > version)
                .map(|(_, raw)| raw.strip_prefix('v').unwrap_or(raw).to_owned()),
        };
    }
}

impl Record {
    fn parse(&self, ecosystem: Ecosystem) -> Parsed<'_> {
        let ranges = self.ranges.iter();
        let versions = self.versions.iter();
        Parsed {
            id: &self.id,
            ranges: ranges
                .map(|events| bounds(ecosystem, events.as_ref()?))
                .collect(),
            versions: versions
                .filter_map(|raw| Version::parse(ecosystem, raw))
                .collect(),
            listed: !self.versions.is_empty(),
        }
    }
}

fn bounds(ecosystem: Ecosystem, events: &[Event]) -> Option<Bounds> {
    let mut range = Bounds {
        bounds: Vec::with_capacity(events.len()),
        limits: Vec::new(),
    };
    for event in events {
        let (raw, bound) = match event {
            Event::Introduced(raw) => (raw, Bound::Introduced),
            Event::Fixed(raw) => (raw, Bound::Fixed),
            Event::LastAffected(raw) => (raw, Bound::LastAffected),
            Event::Limit(raw) => {
                range.limits.push(match raw.as_str() {
                    "*" => None,
                    raw => Some(Version::bound(ecosystem, raw)?),
                });
                continue;
            }
        };
        range.bounds.push((Version::bound(ecosystem, raw)?, bound));
    }
    range.bounds.sort_by(|(a, _), (b, _)| a.cmp(b));
    Some(range)
}

impl Bounds {
    /// By the rules of the OSV format.
    fn contain(&self, version: &Version) -> bool {
        let mut affected = false;
        for (bound, kind) in &self.bounds {
            match kind {
                Bound::Introduced if version >= bound => affected = true,
                Bound::Fixed if version >= bound => affected = false,
                Bound::LastAffected if version > bound => affected = false,
                _ => {}
            }
        }
        let below = |limit: &Option<Version>| limit.as_ref().is_none_or(|limit| version < limit);
        affected && (self.limits.is_empty() || self.limits.iter().any(below))
    }
}

impl Parsed<'_> {
    /// Whether the advisory affects `version`. `None` when it does not say that in a form that can be compared: a list beside
    /// a range adds to it, so a version that is not listed can still be in a range that nobody can read.
    fn affects(&self, version: &Version) -> Option<bool> {
        let mut ranges = self.ranges.iter().flatten();
        if self.versions.contains(version) || ranges.any(|range| range.contain(version)) {
            return Some(true);
        }
        let said = self.listed || !self.ranges.is_empty();
        (said && self.ranges.iter().all(Option::is_some)).then_some(false)
    }
}
