//! One catalog: what its public source says about each package, in one file.
//!
//! The first line says where the copy comes from ([`Header`]). Then each line is one package: its name as a JSON string, a tab, and an
//! [`Entry`] for each advisory that names it. One line has the places of the withdrawn advisories by ID, as such a record can name no
//! package any more. The [`About`] of every advisory follow, each on a line of its own, and an entry has the place of its one. A distribution says the same of thousands of packages, so that is kept once. A match reads the packages once,
//! decodes only the lines that it asks for, and looks up the advisories that it found.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::File,
    io::{self, BufRead as _, BufReader, Read, Seek as _, SeekFrom, Write as _},
    path::Path,
};

use chrono::{DateTime, NaiveDate, Utc};
use orbit_proto::{
    advisories::{
        AffectedRange, Assess, Catalog, Database, KnownExploited, Match, Record, Ruling, Severity,
        SeverityBasis, Verdict,
    },
    dependencies::Package,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zip::ZipArchive;

use super::version::Version;

/// A file in another form is no catalog, and the feed is read again.
const FORMAT: u32 = 4;
/// The largest record so far has 14 MB.
const MAX_RECORD: u64 = 64 * 1024 * 1024;
/// The records of Ubuntu have 16 GB, nearly all of it lists of versions that are not kept.
const MAX_TOTAL: u64 = 64 * 1024 * 1024 * 1024;

/// The memory that the strongest preset of xz needs, twice.
const MAX_WINDOW_KIB: u32 = 128 * 1024;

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
    /// The releases of a distribution that it covers. Nothing is known of a package in any other.
    releases: BTreeSet<String>,
    /// How many bytes the lines of the packages have.
    packages: u64,
    /// How many bytes the line of the withdrawn advisories has.
    withdrawn: u64,
}

/// What one advisory says about one package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    /// Where its [`About`] is, from the first one on.
    at: u64,
    /// Every version is affected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    every: bool,
    /// `None` for a range that is not one of versions, such as of commits. It can hold a version all the same.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ranges: Vec<Option<Vec<Event>>>,
    /// The versions that are listed and in none of the ranges that can be compared.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    versions: Vec<String>,
    /// The vendor's own for this package in this release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    severity: Option<Severity>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    withdrawn: bool,
}

/// What an advisory says whatever the package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct About {
    id: String,
    aliases: BTreeSet<String>,
    upstream: BTreeSet<String>,
    published_at: Option<DateTime<Utc>>,
    modified_at: Option<DateTime<Utc>>,
    withdrawn_at: Option<DateTime<Utc>>,
    severity: Option<Severity>,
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
    published: Option<String>,
    modified: Option<String>,
    withdrawn: Option<String>,
    #[serde(default)]
    aliases: BTreeSet<String>,
    #[serde(default)]
    upstream: BTreeSet<String>,
    #[serde(default)]
    severity: Vec<Scored>,
    #[serde(default)]
    affected: Vec<Affected>,
    /// Each database has its own keys here.
    database_specific: Option<Words>,
}

#[derive(Deserialize)]
struct Affected {
    package: Option<Identity>,
    #[serde(default)]
    ranges: Vec<Range>,
    #[serde(default)]
    versions: Vec<String>,
    #[serde(default)]
    severity: Vec<Scored>,
    ecosystem_specific: Option<Words>,
}

#[derive(Deserialize)]
struct Identity {
    ecosystem: String,
    name: String,
}

#[derive(Deserialize)]
struct Scored {
    r#type: String,
    score: String,
}

/// The severities that a publisher gives in a word.
#[derive(Deserialize)]
struct Words {
    severity: Option<serde_json::Value>,
    urgency: Option<serde_json::Value>,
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

/// The severity that counts for every package of an advisory: the vendor's word, or else a CVSS vector, the newest kind first, or
/// else the word of the database.
fn severity(scores: Vec<Scored>, words: Option<Words>) -> Option<Severity> {
    let preferred = |scored: &Scored| match scored.r#type.as_str() {
        "CVSS_V4" => 1,
        "CVSS_V3" => 2,
        "CVSS_V2" => 3,
        _ => 0,
    };
    let scored = scores.into_iter().min_by_key(preferred);
    let scored = scored.map(|scored| Severity {
        basis: if preferred(&scored) == 0 {
            SeverityBasis::Vendor
        } else {
            SeverityBasis::Cvss
        },
        kind: scored.r#type,
        score: scored.score,
    });
    scored.or_else(|| {
        let word = words?.severity?.as_str()?.to_owned();
        Some(Severity {
            basis: SeverityBasis::Database,
            kind: "database".into(),
            score: word.to_ascii_lowercase(),
        })
    })
}

impl Affected {
    /// What the vendor says of the severity for this package in this release. Debian has words that say nothing of it.
    fn severity(&mut self, catalog: Catalog) -> Option<Severity> {
        let basis = SeverityBasis::Release;
        if let Some(scored) = self.severity.pop() {
            return Some(Severity {
                basis,
                kind: scored.r#type,
                score: scored.score,
            });
        }
        let word = self.ecosystem_specific.as_ref()?.urgency.as_ref()?;
        let word = word
            .as_str()
            .filter(|word| !["not yet assigned", "end-of-life"].contains(word));
        word.filter(|_| catalog == Catalog::Debian)
            .map(|word| Severity {
                basis,
                kind: "Debian".into(),
                score: word.to_owned(),
            })
    }
}

/// The name of the ecosystem in the feed.
pub(super) const fn osv_name(catalog: Catalog) -> &'static str {
    match catalog {
        Catalog::Composer => "Packagist",
        Catalog::Npm => "npm",
        Catalog::Cargo => "crates.io",
        Catalog::Debian => "Debian",
        Catalog::Ubuntu => "Ubuntu",
        Catalog::KnownExploited => "CISA KEV",
    }
}

/// The name that the lines of a catalog start with. Advisories write names in other ways than lockfiles where the registry takes
/// both for the same package: Packagist and crates.io ignore case, and crates.io takes `_` for `-`. A distribution has its packages
/// apart for each release.
fn key(catalog: Catalog, release: Option<&str>, name: &str) -> io::Result<String> {
    Ok(match catalog {
        Catalog::Composer => serde_json::to_string(&name.to_ascii_lowercase())?,
        Catalog::Cargo => serde_json::to_string(&name.to_ascii_lowercase().replace('_', "-"))?,
        _ => match release {
            Some(release) => serde_json::to_string(&format!("{release}/{name}"))?,
            None => serde_json::to_string(name)?,
        },
    })
}

/// Which packages the ecosystem of a record means.
enum Scope {
    /// Those of a registry, or of one release of a distribution.
    All(Option<String>),
    /// Those of that release, with fixes that only some machines get.
    Subscribers(String),
}

fn scope(catalog: Catalog, ecosystem: &str) -> Option<Scope> {
    let mut parts = ecosystem.split(':');
    if parts.next() != Some(osv_name(catalog)) {
        return None;
    }
    // `Packagist:https://packages.drupal.org/8` is Packagist's, from another repository.
    if !matches!(catalog, Catalog::Debian | Catalog::Ubuntu) {
        return Some(Scope::All(None));
    }
    let parts: Vec<_> = parts.filter(|part| *part != "LTS").collect();
    let is_release = |part: &str| part.starts_with(|c: char| c.is_ascii_digit());
    match parts[..] {
        [release] if is_release(release) => Some(Scope::All(Some(release.to_owned()))),
        ["Pro", release] if is_release(release) => Some(Scope::Subscribers(release.to_owned())),
        // Kernels and libraries of their own, which no package of the release is.
        _ => None,
    }
}

/// The databases in the feeds, by the start of their advisory IDs. <https://google.github.io/osv.dev/data/>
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
        "DEBIAN" | "DSA" | "DLA" | "DTSA" => (
            "Debian Security Tracker",
            "CC-BY-4.0",
            "https://security-tracker.debian.org/tracker/",
        ),
        "UBUNTU" | "USN" | "LSN" => (
            "Ubuntu Security Notices",
            "CC-BY-SA-4.0",
            "https://github.com/canonical/ubuntu-security-notices",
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

/// A catalog that is being made.
#[derive(Default)]
struct Draft {
    /// The entries of each package, as JSON with a comma after each.
    packages: BTreeMap<String, Vec<u8>>,
    abouts: Vec<u8>,
    /// Where the [`About`] of each withdrawn advisory is.
    withdrawn: BTreeMap<String, u64>,
    databases: BTreeSet<Database>,
    releases: BTreeSet<String>,
    total: u64,
    bytes: Vec<u8>,
}

impl Draft {
    /// Takes in one file of the archive.
    fn add(&mut self, catalog: Catalog, file: impl Read) -> io::Result<()> {
        self.bytes.clear();
        file.take(MAX_RECORD + 1).read_to_end(&mut self.bytes)?;
        let size = self.bytes.len() as u64;
        self.total += size;
        if size > MAX_RECORD || self.total > MAX_TOTAL {
            return Err(io::Error::other("the feed is larger than expected"));
        }
        let advisory: Advisory = serde_json::from_slice(&self.bytes)?;
        let withdrawn = advisory.withdrawn.is_some();
        let at = self.abouts.len() as u64;
        let mut entries: Vec<(String, Entry)> = Vec::new();
        let mut subscribers = Vec::new();
        for mut affected in advisory.affected {
            let Some(package) = affected.package.take() else {
                continue;
            };
            let release = match scope(catalog, &package.ecosystem) {
                Some(Scope::All(release)) => release,
                Some(Scope::Subscribers(release)) => {
                    subscribers.push(key(catalog, Some(&release), &package.name)?);
                    continue;
                }
                None => continue,
            };
            let severity = affected.severity(catalog);
            let ranges = affected.ranges.into_iter().map(Range::ordered);
            // Nobody is affected by one that was taken back, so its ranges do not have to be complete.
            let mut ranges: Vec<_> = if withdrawn {
                ranges.map(Result::unwrap_or_default).collect()
            } else {
                ranges.collect::<io::Result<_>>()?
            };
            // A feed lists most versions of a range once more.
            let comparable: Vec<_> = ranges
                .iter()
                .filter_map(|events| bounds(catalog, events.as_ref()?))
                .collect();
            let mut versions = affected.versions;
            versions.retain(|raw| {
                let version = Version::parse(catalog, raw);
                !version.is_some_and(|version| comparable.iter().any(|one| one.contain(&version)))
            });
            let whole = [Some(vec![Event::Introduced("0".into())])];
            let every = ranges == whole;
            if every {
                ranges.clear();
            }
            let name = key(catalog, release.as_deref(), &package.name)?;
            self.releases.extend(release);
            let entry = Entry {
                at,
                every,
                ranges,
                versions,
                severity,
                withdrawn,
            };
            entries.push((name, entry));
        }
        // What only subscribers get fixed can be open for everybody else, and the record does not say so.
        for name in subscribers {
            if !withdrawn && !entries.iter().any(|(known, _)| *known == name) {
                let entry = Entry {
                    at,
                    every: false,
                    ranges: vec![None],
                    versions: Vec::new(),
                    severity: None,
                    withdrawn,
                };
                entries.push((name, entry));
            }
        }
        if withdrawn {
            self.withdrawn.insert(advisory.id.clone(), at);
        } else if entries.is_empty() {
            return Ok(());
        }
        for (name, entry) in entries {
            let line = self.packages.entry(name).or_default();
            serde_json::to_writer(&mut *line, &entry)?;
            line.push(b',');
        }
        if !withdrawn {
            self.databases.insert(database(&advisory.id));
        }
        let date = |text: Option<String>| {
            let at = DateTime::parse_from_rfc3339(&text?).ok()?;
            Some(at.to_utc())
        };
        let about = About {
            id: advisory.id,
            aliases: advisory.aliases,
            upstream: advisory.upstream,
            published_at: date(advisory.published),
            modified_at: date(advisory.modified),
            withdrawn_at: date(advisory.withdrawn),
            severity: severity(advisory.severity, advisory.database_specific),
        };
        serde_json::to_writer(&mut self.abouts, &about)?;
        self.abouts.push(b'\n');
        Ok(())
    }

    fn finish(self, origin: Origin) -> io::Result<Vec<u8>> {
        if self.databases.is_empty() {
            return Err(io::Error::other("the feed has no advisory"));
        }
        let mut packages = Vec::new();
        for (name, mut entries) in self.packages {
            entries.pop();
            write!(packages, "{name}\t[")?;
            packages.append(&mut entries);
            packages.extend(b"]\n");
        }
        let mut withdrawn = serde_json::to_vec(&self.withdrawn)?;
        withdrawn.push(b'\n');
        let header = Header {
            format: FORMAT,
            origin,
            databases: self.databases.into_iter().collect(),
            releases: self.releases,
            packages: packages.len() as u64,
            withdrawn: withdrawn.len() as u64,
        };
        let mut lines = serde_json::to_vec(&header)?;
        lines.push(b'\n');
        lines.append(&mut packages);
        lines.append(&mut withdrawn);
        lines.extend(self.abouts);
        Ok(lines)
    }
}

/// Makes the catalog from the whole `archive` of its feed. An archive with a part that cannot be read, or without any advisory,
/// makes none: what is missing from a catalog would look clean.
pub(super) fn import(catalog: Catalog, archive: File, origin: Origin) -> io::Result<Vec<u8>> {
    let mut draft = Draft::default();
    match catalog {
        Catalog::KnownExploited => return known_exploited(archive, origin),
        Catalog::Ubuntu => {
            let archive = BufReader::new(archive);
            let archive = lzma_rust2::XzReader::new_mem_limit(archive, true, MAX_WINDOW_KIB);
            let mut archive = tar::Archive::new(archive);
            for entry in archive.entries()? {
                let entry = entry?;
                let path = entry.path_bytes();
                if entry.header().entry_type().is_file() && path.ends_with(b".json") {
                    draft.add(catalog, entry)?;
                }
            }
        }
        _ => {
            let mut archive = ZipArchive::new(BufReader::new(archive))?;
            for index in 0..archive.len() {
                let entry = archive.by_index(index)?;
                if !entry.is_dir() {
                    draft.add(catalog, entry)?;
                }
            }
        }
    }
    draft.finish(origin)
}

/// The catalog that CISA publishes, which has one entry for each vulnerability.
#[derive(Deserialize)]
struct Exploited {
    vulnerabilities: Vec<ExploitedOne>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExploitedOne {
    #[serde(rename = "cveID")]
    cve: String,
    date_added: NaiveDate,
}

fn known_exploited(file: File, origin: Origin) -> io::Result<Vec<u8>> {
    let found: Exploited = serde_json::from_reader(BufReader::new(file).take(MAX_RECORD))?;
    if found.vulnerabilities.is_empty() {
        return Err(io::Error::other("the feed has no vulnerability"));
    }
    let added: BTreeMap<_, _> = found
        .vulnerabilities
        .into_iter()
        .map(|one| (one.cve, one.date_added))
        .collect();
    let header = Header {
        format: FORMAT,
        origin,
        databases: vec![Database {
            name: "CISA Known Exploited Vulnerabilities".into(),
            licence: Some("CC0-1.0".into()),
            url: Some("https://www.cisa.gov/known-exploited-vulnerabilities-catalog".into()),
        }],
        releases: BTreeSet::new(),
        packages: 0,
        withdrawn: 0,
    };
    let mut lines = serde_json::to_vec(&header)?;
    lines.push(b'\n');
    serde_json::to_writer(&mut lines, &added)?;
    Ok(lines)
}

/// The dates at which vulnerabilities were added to the catalog of exploited ones.
pub(super) type Dates = BTreeMap<String, NaiveDate>;

/// A catalog in its file.
pub(super) struct Copy {
    pub header: Header,
    catalog: Catalog,
    file: BufReader<File>,
    /// Where the packages begin.
    start: u64,
}

impl Copy {
    /// The one in the file at `path`. `None` without one in this form that came from `source`.
    pub(super) fn open(catalog: Catalog, path: &Path, source: &str) -> io::Result<Option<Self>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut file = BufReader::with_capacity(256 * 1024, file);
        let mut first = Vec::new();
        let start = file.read_until(b'\n', &mut first)? as u64;
        let header = serde_json::from_slice::<Header>(&first).ok();
        Ok(header
            .filter(|header| header.format == FORMAT && header.origin.source == source)
            .map(|header| Self {
                header,
                catalog,
                file,
                start,
            }))
    }

    pub(super) fn dates(&mut self) -> io::Result<Dates> {
        self.file.seek(SeekFrom::Start(self.start))?;
        Ok(serde_json::from_reader(&mut self.file)?)
    }

    /// What the catalog has of the packages that `wanted` names, each with what that has for it.
    fn entries<T>(&mut self, mut wanted: HashMap<Vec<u8>, T>) -> io::Result<Vec<(T, Vec<Entry>)>> {
        self.file.seek(SeekFrom::Start(self.start))?;
        let mut left = self.header.packages;
        let mut line = Vec::new();
        let mut found = Vec::new();
        while !wanted.is_empty() && left > 0 {
            line.clear();
            let read = self.file.read_until(b'\n', &mut line)? as u64;
            // JSON escapes a tab, so the first one ends the name.
            let end = line.iter().position(|byte| *byte == b'\t');
            let Some(end) = end.filter(|_| read > 0) else {
                return Err(io::Error::other("a line of the catalog has no package"));
            };
            left = left.saturating_sub(read);
            if let Some(of) = wanted.remove(&line[..end]) {
                found.push((of, serde_json::from_slice(&line[end + 1..])?));
            }
        }
        Ok(found)
    }

    fn about(&mut self, at: u64) -> io::Result<About> {
        let abouts = self.start + self.header.packages + self.header.withdrawn;
        self.line(abouts + at)
    }

    fn line<T: DeserializeOwned>(&mut self, at: u64) -> io::Result<T> {
        self.file.seek(SeekFrom::Start(at))?;
        let mut line = Vec::new();
        self.file.read_until(b'\n', &mut line)?;
        Ok(serde_json::from_slice(&line)?)
    }

    /// What the catalog says about each of `packages`, which are all of its ecosystem, had it been checked just now.
    pub(super) fn matches(&mut self, packages: &[&Package]) -> io::Result<Vec<Match>> {
        let mut found = vec![Match::default(); packages.len()];
        let mut wanted: HashMap<_, Vec<_>> = HashMap::new();
        for (index, package) in packages.iter().enumerate() {
            if let Some(version) = Version::parse(self.catalog, &package.version) {
                // A package that no line names has no advisory.
                found[index].advisory_ids = Some(BTreeSet::new());
                let name = key(self.catalog, None, &package.name)?.into_bytes();
                wanted.entry(name).or_default().push((index, version));
            }
        }
        for (versions, mut entries) in self.entries(wanted)? {
            entries.retain(|entry| !entry.withdrawn);
            for (index, known, update) in judge(self.catalog, &entries, versions) {
                let ids: Option<io::Result<_>> = known.map(|found| {
                    let found = found.into_iter();
                    found.map(|at| Ok(self.about(at)?.id)).collect()
                });
                found[index] = Match {
                    advisory_ids: ids.transpose()?,
                    update,
                };
            }
        }
        Ok(found)
    }

    /// Rules on those subjects of `call` that are of this catalog. Each ruling is in `found` by its subject and ID, without its
    /// record. That is where its entries are, and is read with [`Self::record`].
    pub(super) fn rule(
        &mut self,
        call: &Assess,
        comparable: &mut [bool],
        found: &mut BTreeMap<(usize, String), Found>,
    ) -> io::Result<()> {
        let mut wanted: HashMap<_, Vec<_>> = HashMap::new();
        for (index, subject) in call.subjects.iter().enumerate() {
            let release = subject.release.as_deref();
            let covered = match release {
                Some(release) => self.header.releases.contains(release),
                None => self.header.releases.is_empty(),
            };
            let version = Version::parse(self.catalog, &subject.version);
            if let Some(version) = version.filter(|_| subject.catalog == self.catalog && covered) {
                comparable[index] = true;
                let name = key(self.catalog, release, &subject.name)?.into_bytes();
                wanted.entry(name).or_default().push((index, version));
            }
        }
        for (subjects, entries) in self.entries(wanted)? {
            // An advisory can have several ranges for one package, each in an entry of its own.
            let mut advisories: BTreeMap<u64, Vec<&Entry>> = BTreeMap::new();
            for entry in &entries {
                advisories.entry(entry.at).or_default().push(entry);
            }
            let parsed: Vec<_> = advisories
                .iter()
                .map(|(at, entries)| {
                    let parsed = entries.iter().map(|entry| entry.parse(self.catalog));
                    (*at, entries, parsed.collect::<Vec<_>>())
                })
                .collect();
            let mut names: HashMap<u64, String> = HashMap::new();
            for (index, version) in subjects {
                let mut asked = call.subjects[index].ids.clone();
                let mut others = Vec::new();
                for (at, entries, parsed) in &parsed {
                    let found_one = Found::of(self.catalog, entries, parsed, &version);
                    if found_one.verdict == Verdict::Affected {
                        let id = self.name(&mut names, *at)?;
                        asked.remove(&id);
                        found.insert((index, id), found_one);
                    } else {
                        others.push((*at, found_one));
                    }
                }
                for (at, other) in others {
                    if asked.is_empty() {
                        break;
                    }
                    let id = self.name(&mut names, at)?;
                    if asked.remove(&id) {
                        found.insert((index, id), other);
                    }
                }
            }
        }
        // A withdrawal counts for whatever the advisory was about, also when it no longer says what that is.
        let mut withdrawn: Option<BTreeMap<String, u64>> = None;
        for (index, subject) in call.subjects.iter().enumerate() {
            for id in &subject.ids {
                let key = (index, id.clone());
                if subject.catalog != self.catalog || found.contains_key(&key) {
                    continue;
                }
                let withdrawn = match &mut withdrawn {
                    Some(withdrawn) => withdrawn,
                    none => none.insert(self.line(self.start + self.header.packages)?),
                };
                if let Some(at) = withdrawn.get(id) {
                    found.insert(key, Found::withdrawn(*at));
                }
            }
        }
        Ok(())
    }

    fn name(&mut self, names: &mut HashMap<u64, String>, at: u64) -> io::Result<String> {
        if let Some(name) = names.get(&at) {
            return Ok(name.clone());
        }
        let name = self.about(at)?.id;
        names.insert(at, name.clone());
        Ok(name)
    }

    /// The ruling of `found` with all that the advisory says of the package.
    pub(super) fn record(
        &mut self,
        subject: usize,
        found: Found,
        exploited: &Dates,
    ) -> io::Result<Ruling> {
        let about = self.about(found.at)?;
        let names = about.aliases.iter().chain(&about.upstream);
        let known_exploited = names.chain([&about.id]).find_map(|name| {
            Some(KnownExploited {
                cve: name.clone(),
                added_on: *exploited.get(name)?,
            })
        });
        Ok(Ruling {
            subject,
            verdict: found.verdict,
            fixed_version: found.fixed_version,
            record: Some(Record {
                database: database(&about.id),
                aliases: about.aliases,
                upstream: about.upstream,
                published_at: about.published_at,
                modified_at: about.modified_at,
                withdrawn_at: about.withdrawn_at,
                severity: found.severity.or(about.severity),
                affected_ranges: found.ranges,
                affected_versions: found.versions,
                fixed_versions: found.fixed_versions,
                known_exploited,
            }),
            id: about.id,
        })
    }
}

/// What the entries of one advisory say about one version.
#[derive(Debug, Clone)]
pub(super) struct Found {
    at: u64,
    pub verdict: Verdict,
    fixed_version: Option<String>,
    severity: Option<Severity>,
    ranges: Vec<AffectedRange>,
    versions: Vec<String>,
    fixed_versions: Vec<String>,
}

impl Found {
    /// That of an advisory that was withdrawn and says nothing of the package.
    fn withdrawn(at: u64) -> Self {
        Self {
            at,
            verdict: Verdict::Withdrawn,
            fixed_version: None,
            severity: None,
            ranges: Vec::new(),
            versions: Vec::new(),
            fixed_versions: Vec::new(),
        }
    }

    fn of(catalog: Catalog, entries: &[&Entry], parsed: &[Parsed], version: &Version) -> Self {
        let says: Vec<_> = parsed.iter().map(|one| one.affects(version)).collect();
        let verdict = if entries.iter().any(|entry| entry.withdrawn) {
            Verdict::Withdrawn
        } else if says.contains(&Some(true)) {
            Verdict::Affected
        } else if says.contains(&None) {
            Verdict::Unknown
        } else {
            Verdict::NotAffected
        };
        let mut ranges = Vec::new();
        let mut fixes: Vec<(Version, &String)> = Vec::new();
        for events in entries.iter().flat_map(|entry| &entry.ranges).flatten() {
            ranges.extend(spans(catalog, events));
            fixes.extend(events.iter().filter_map(|event| match event {
                Event::Fixed(raw) => Some((Version::parse(catalog, raw)?, raw)),
                _ => None,
            }));
        }
        if entries.iter().any(|entry| entry.every) {
            ranges.push(AffectedRange {
                introduced: Some("0".into()),
                ..AffectedRange::default()
            });
        }
        fixes.sort();
        fixes.dedup_by(|(next, _), (kept, _)| next == kept);
        let versions = entries.iter().flat_map(|entry| &entry.versions);
        Self {
            at: entries[0].at,
            verdict,
            fixed_version: fixes
                .iter()
                .find(|(fixed, _)| verdict == Verdict::Affected && fixed > version)
                .map(|(_, raw)| (*raw).clone()),
            severity: entries.iter().find_map(|entry| entry.severity.clone()),
            versions: versions.cloned().collect(),
            fixed_versions: fixes.into_iter().map(|(_, raw)| raw.clone()).collect(),
            ranges,
        }
    }
}

/// A range as the versions that it has from one to another. Its events can come in any order, and are in that of their versions as far
/// as those can be compared.
fn spans(catalog: Catalog, events: &[Event]) -> Vec<AffectedRange> {
    let limits = events.iter().filter_map(|event| match event {
        Event::Limit(raw) => Some(raw.clone()),
        _ => None,
    });
    let limits: Vec<_> = limits.collect();
    let place = |event: &&Event| match event {
        Event::Introduced(raw) | Event::Fixed(raw) | Event::LastAffected(raw) => {
            Version::bound(catalog, raw)
        }
        Event::Limit(_) => None,
    };
    let bounds = events.iter();
    let mut bounds: Vec<_> = bounds
        .filter(|event| !matches!(event, Event::Limit(_)))
        .collect();
    if bounds.iter().all(|event| place(event).is_some()) {
        bounds.sort_by_cached_key(place);
    }
    let mut spans: Vec<AffectedRange> = Vec::new();
    for event in bounds {
        match event {
            Event::Introduced(raw) => spans.push(AffectedRange {
                introduced: Some(raw.clone()),
                limits: limits.clone(),
                ..AffectedRange::default()
            }),
            Event::Fixed(raw) => {
                if let Some(last) = spans.last_mut() {
                    last.fixed = Some(raw.clone());
                }
            }
            Event::LastAffected(raw) => {
                if let Some(last) = spans.last_mut() {
                    last.last_affected = Some(raw.clone());
                }
            }
            Event::Limit(_) => {}
        }
    }
    spans
}

/// An entry whose versions are ready to be compared. `None` stands for a range that cannot be.
struct Parsed {
    at: u64,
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

/// What the `entries` of one package say about its `versions`: for each where its answer goes, the places of the advisories that
/// affect it unless that is unknown, and the newest fix above it.
fn judge(
    catalog: Catalog,
    entries: &[Entry],
    versions: Vec<(usize, Version)>,
) -> Vec<(usize, Option<BTreeSet<u64>>, Option<String>)> {
    let parsed: Vec<_> = entries.iter().map(|entry| entry.parse(catalog)).collect();
    let clean = |version: &Version| {
        parsed
            .iter()
            .all(|entry| entry.affects(version) == Some(false))
    };
    // The newest first.
    let mut fixes: Vec<_> = entries
        .iter()
        .flat_map(|entry| entry.ranges.iter().flatten().flatten())
        .filter_map(|event| match event {
            Event::Fixed(raw) => Some((Version::parse(catalog, raw)?, raw)),
            _ => None,
        })
        .filter(|(version, raw)| version.stable(raw))
        .collect();
    fixes.sort_by(|a, b| b.cmp(a));
    fixes.dedup_by(|(a, _), (b, _)| a == b);
    let newest = fixes.into_iter().find(|(version, _)| clean(version));
    let versions = versions.into_iter().map(|(index, version)| {
        let mut found = BTreeSet::new();
        let mut unknown = false;
        for entry in &parsed {
            match entry.affects(&version) {
                Some(true) => {
                    found.insert(entry.at);
                }
                Some(false) => {}
                None => unknown = true,
            }
        }
        // An advisory that cannot be decided may affect it, so no match is no clean result then.
        let known = (!unknown || !found.is_empty()).then_some(found);
        let update = newest.as_ref().filter(|(newest, _)| *newest > version);
        let update = update.map(|(_, raw)| raw.strip_prefix('v').unwrap_or(raw).to_owned());
        (index, known, update)
    });
    versions.collect()
}

impl Entry {
    fn parse(&self, catalog: Catalog) -> Parsed {
        let every = self
            .every
            .then(|| bounds(catalog, &[Event::Introduced("0".into())]));
        let ranges = self.ranges.iter();
        let versions = self.versions.iter();
        Parsed {
            at: self.at,
            ranges: ranges
                .map(|events| bounds(catalog, events.as_ref()?))
                .chain(every)
                .collect(),
            versions: versions
                .filter_map(|raw| Version::parse(catalog, raw))
                .collect(),
            listed: !self.versions.is_empty(),
        }
    }
}

fn bounds(catalog: Catalog, events: &[Event]) -> Option<Bounds> {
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
                    raw => Some(Version::bound(catalog, raw)?),
                });
                continue;
            }
        };
        range.bounds.push((Version::bound(catalog, raw)?, bound));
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

impl Parsed {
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
