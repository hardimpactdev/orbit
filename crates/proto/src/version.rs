//! Tool version constraints: the one rule the Hub (admission) and the agent (candidate check) share.
//!
//! Ported from Orbit:
//! - [`normalize_semver`] is `SemverVersionNormalizer` and [`normalize_debian`] is `DebianVersionNormalizer`
//!   (the old PHP Hub's `app/Domain/Tools/`): an apt version compares by its upstream part, without epoch and revision.
//! - [`Constraint`] supports Composer numeric ranges (`^1.2`, `~1.2`, `>=1.2 <2`, `1.2.*`, `1.0 - 2.0`, `!=1.3`,
//!   `||` alternatives) with node-semver comparison, including prereleases. A version below a range's lower bound
//!   never matches through a prerelease. Orbit rewrites `>=1.2.3` to `>=1.2.3-0` and `<2.0.0` to `<2.0.0-0`.

use std::cmp::Ordering;
use std::fmt;

/// The longest constraint or version Orbit accepts.
const MAX_LEN: usize = 255;

/// One prerelease identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Ident {
    Number(u64),
    Text(String),
}

impl Ord for Ident {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.cmp(b),
            (Self::Number(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Number(_)) => Ordering::Greater,
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Ident {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A SemVer version as constraints compare it; build metadata is dropped.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<Ident>,
}

impl Version {
    const fn plain(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
            pre: Vec::new(),
        }
    }

    /// The same version with prerelease `0`, the lowest version of its triple.
    fn lowest(&self) -> Self {
        Self {
            pre: vec![Ident::Number(0)],
            ..self.clone()
        }
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        for (i, ident) in self.pre.iter().enumerate() {
            f.write_str(if i == 0 { "-" } else { "." })?;
            match ident {
                Ident::Number(n) => write!(f, "{n}")?,
                Ident::Text(t) => f.write_str(t)?,
            }
        }
        Ok(())
    }
}

/// A number without a leading zero.
fn number(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0'))
    {
        return None;
    }
    s.parse().ok()
}

fn identifiers(s: &str, numeric_rule: bool) -> Option<Vec<Ident>> {
    s.split('.')
        .map(|part| {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return None;
            }
            if part.bytes().all(|b| b.is_ascii_digit()) {
                // A numeric prerelease identifier has no leading zero; build metadata may.
                return if numeric_rule {
                    number(part).map(Ident::Number)
                } else {
                    Some(Ident::Number(0))
                };
            }
            Some(Ident::Text(part.to_owned()))
        })
        .collect()
}

/// `v?MAJOR.MINOR[.PATCH][-pre][+build]`, Orbit's `SemverVersionNormalizer`: a missing patch is `0`.
pub fn normalize_semver(raw: &str) -> Option<Version> {
    if raw.len() > MAX_LEN {
        return None;
    }
    let raw = raw.strip_prefix('v').unwrap_or(raw);
    let (rest, build) = match raw.split_once('+') {
        Some((rest, build)) => (rest, Some(build)),
        None => (raw, None),
    };
    if let Some(build) = build {
        identifiers(build, false)?;
    }
    let (core, pre) = match rest.split_once('-') {
        Some((core, pre)) => (core, identifiers(pre, true)?),
        None => (rest, Vec::new()),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    Some(Version {
        major: number(parts[0])?,
        minor: number(parts[1])?,
        patch: parts.get(2).map_or(Some(0), |p| number(p))?,
        pre,
    })
}

/// An apt version as a constraint compares it, Orbit's `DebianVersionNormalizer`: the epoch and the Debian revision (after
/// the last `-`) go; the upstream version must be SemVer without `+`. `1:2.43.0-1ubuntu7` is `2.43.0`.
pub fn normalize_debian(raw: &str) -> Option<Version> {
    if raw.len() > MAX_LEN || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let without_epoch = match raw.split_once(':') {
        Some((epoch, rest)) => {
            number(epoch)?;
            rest
        }
        None => raw,
    };
    let upstream = without_epoch
        .rsplit_once('-')
        .map_or(without_epoch, |(upstream, _)| upstream);
    if upstream.contains('+') {
        return None;
    }
    normalize_semver(upstream)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Eq,
    Gt,
    Gte,
    Lt,
    Lte,
}

/// One comparator; `excluded` turns it into "anything but".
#[derive(Debug, Clone, PartialEq, Eq)]
struct Comparator {
    op: Op,
    version: Version,
}

impl Comparator {
    fn matches(&self, v: &Version) -> bool {
        let order = v.cmp(&self.version);
        match self.op {
            Op::Eq => order == Ordering::Equal,
            Op::Gt => order == Ordering::Greater,
            Op::Gte => order != Ordering::Less,
            Op::Lt => order == Ordering::Less,
            Op::Lte => order != Ordering::Greater,
        }
    }

    /// Orbit's rewrite: `>=X` and `<X` of a release triple start at `X-0`.
    fn new(op: Op, version: Version) -> Self {
        let version = if matches!(op, Op::Gte | Op::Lt) && version.pre.is_empty() {
            version.lowest()
        } else {
            version
        };
        Self { op, version }
    }
}

/// One term of a group: every comparator matches, or (excluded) not all do.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Term {
    all: Vec<Comparator>,
    excluded: bool,
}

impl Term {
    fn matches(&self, v: &Version) -> bool {
        self.all.iter().all(|c| c.matches(v)) != self.excluded
    }
}

/// A checked Tool version constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Constraint {
    alternatives: Vec<Vec<Term>>,
}

/// Why a constraint does not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstraintError(String);

impl fmt::Display for ConstraintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConstraintError {}

fn bad(why: impl Into<String>) -> ConstraintError {
    ConstraintError(why.into())
}

/// The number after `n`: a bound past `u64::MAX` has no version, so the constraint is refused rather than wrapped.
fn next(n: u64) -> Result<u64, ConstraintError> {
    n.checked_add(1)
        .ok_or_else(|| bad(format!("version number {n} has no successor")))
}

/// A partial version: 1 to 3 numbers, each of which may be a wildcard (`x`, `X`, `*`) after the first wildcard.
struct Partial {
    numbers: Vec<u64>,
    pre: Vec<Ident>,
}

impl Partial {
    /// `v?1`, `1.2`, `1.2.3`, `1.2.3-beta`, `1.x`, `1.2.*`, `*`.
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.strip_prefix('v').unwrap_or(raw);
        let raw = raw.split_once('+').map_or(raw, |(r, _)| r);
        let (core, pre) = match raw.split_once('-') {
            Some((core, pre)) => (core, identifiers(pre, true)?),
            None => (raw, Vec::new()),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            return None;
        }
        let mut numbers = Vec::new();
        let mut wild = false;
        for part in &parts {
            if matches!(*part, "x" | "X" | "*") {
                wild = true;
            } else if wild {
                return None;
            } else {
                numbers.push(number(part)?);
            }
        }
        // A prerelease needs a full triple.
        if !pre.is_empty() && numbers.len() != 3 {
            return None;
        }
        Some(Self { numbers, pre })
    }

    fn floor(&self) -> Version {
        let n = |i: usize| self.numbers.get(i).copied().unwrap_or(0);
        Version {
            major: n(0),
            minor: n(1),
            patch: n(2),
            pre: self.pre.clone(),
        }
    }

    /// The first version past every version this partial names: `1.2` → `1.3.0-0`.
    fn ceiling(&self) -> Result<Option<Version>, ConstraintError> {
        Ok(match self.numbers.as_slice() {
            [] => None,
            [major] => Some(Version::plain(next(*major)?, 0, 0).lowest()),
            [major, minor] => Some(Version::plain(*major, next(*minor)?, 0).lowest()),
            _ => None,
        })
    }

    fn is_full(&self) -> bool {
        self.numbers.len() == 3
    }

    /// node-semver's reading of `<op><partial>`, with Orbit's rewrite.
    fn comparators(&self, op: &str) -> Result<Vec<Comparator>, ConstraintError> {
        let floor = self.floor();
        if !self.is_full() {
            // A wildcard or short version: a range over what it names.
            let Some(ceiling) = self.ceiling()? else {
                // `*`: everything, as `>=0.0.0-0`.
                return Ok(match op {
                    "" | "=" | ">=" | "<=" | "^" | "~" => {
                        vec![Comparator::new(Op::Gte, Version::plain(0, 0, 0))]
                    }
                    _ => vec![Comparator::new(Op::Lt, Version::plain(0, 0, 0))],
                });
            };
            return Ok(match op {
                "" | "=" => vec![
                    Comparator::new(Op::Gte, floor),
                    Comparator::new(Op::Lt, ceiling),
                ],
                ">=" => vec![Comparator::new(Op::Gte, floor)],
                ">" => vec![Comparator::new(Op::Gte, ceiling)],
                "<" => vec![Comparator::new(Op::Lt, floor)],
                "<=" => vec![Comparator::new(Op::Lt, ceiling)],
                "^" => vec![
                    Comparator::new(Op::Gte, floor.clone()),
                    Comparator::new(Op::Lt, caret(&floor, self.numbers.len())?),
                ],
                "~" => vec![
                    Comparator::new(Op::Gte, floor),
                    Comparator::new(Op::Lt, ceiling),
                ],
                _ => return Err(bad(format!("unknown operator {op}"))),
            });
        }
        Ok(match op {
            "" | "=" => vec![Comparator::new(Op::Eq, floor)],
            ">" => vec![Comparator::new(Op::Gt, floor)],
            ">=" => vec![Comparator::new(Op::Gte, floor)],
            "<" => vec![Comparator::new(Op::Lt, floor)],
            "<=" => vec![Comparator::new(Op::Lte, floor)],
            "^" => {
                let upper = caret(&floor, 3)?;
                vec![
                    Comparator::new(Op::Gte, floor),
                    Comparator::new(Op::Lt, upper),
                ]
            }
            "~" => {
                let upper = Version::plain(floor.major, next(floor.minor)?, 0).lowest();
                vec![
                    Comparator::new(Op::Gte, floor),
                    Comparator::new(Op::Lt, upper),
                ]
            }
            _ => return Err(bad(format!("unknown operator {op}"))),
        })
    }
}

/// node-semver's caret ceiling: the first version that changes the left-most non-zero number of the given ones.
fn caret(floor: &Version, given: usize) -> Result<Version, ConstraintError> {
    Ok(if floor.major > 0 || given == 1 {
        Version::plain(next(floor.major)?, 0, 0).lowest()
    } else if floor.minor > 0 || given == 2 {
        Version::plain(0, next(floor.minor)?, 0).lowest()
    } else {
        Version::plain(0, 0, next(floor.patch)?).lowest()
    })
}

/// Splits `term` into its operator and the rest.
fn operator(term: &str) -> (&str, &str) {
    for op in [">=", "<=", "!=", "<>", "==", ">", "<", "=", "^", "~"] {
        if let Some(rest) = term.strip_prefix(op) {
            return (op, rest);
        }
    }
    ("", term)
}

fn term(raw: &str) -> Result<Term, ConstraintError> {
    let (op, rest) = operator(raw);
    let invalid = || bad(format!("invalid constraint term {raw:?}"));
    let excluded = matches!(op, "!=" | "<>");
    let partial = Partial::parse(rest).ok_or_else(invalid)?;
    // Orbit pads a plain numeric term to three numbers: `=1.2` is exactly `1.2.0`, `!=1` is "not 1.0.0".
    let numeric = partial.pre.is_empty() && !rest.contains(['x', 'X', '*']);
    let all = if excluded || (numeric && matches!(op, "" | "=" | "==")) {
        if !numeric && !partial.is_full() {
            return Err(invalid());
        }
        vec![Comparator::new(Op::Eq, partial.floor())]
    } else if op == "~" && numeric && !partial.is_full() {
        // Composer's `~1.2`: at least 1.2, below the next major.
        vec![
            Comparator::new(Op::Gte, partial.floor()),
            Comparator::new(Op::Lt, Version::plain(next(partial.floor().major)?, 0, 0)),
        ]
    } else if numeric {
        let padded = Partial {
            numbers: {
                let mut n = partial.numbers.clone();
                n.resize(3, 0);
                n
            },
            pre: Vec::new(),
        };
        // Orbit pads first, so `^1.2` has the caret ceiling of `1.2.0`.
        padded.comparators(if op == "==" { "=" } else { op })?
    } else {
        partial.comparators(if op == "==" { "=" } else { op })?
    };
    Ok(Term { all, excluded })
}

/// `A - B`: at least `A`, at most `B` (a short `B` covers every version it names).
fn hyphen(raw: &str) -> Result<Term, ConstraintError> {
    let invalid = || bad(format!("invalid range {raw:?}"));
    let words: Vec<&str> = raw.split_whitespace().collect();
    let [from, "-", to] = words.as_slice() else {
        return Err(invalid());
    };
    let from = Partial::parse(from).ok_or_else(invalid)?;
    let to = Partial::parse(to).ok_or_else(invalid)?;
    let mut all = vec![Comparator::new(Op::Gte, from.floor())];
    if to.is_full() {
        all.push(Comparator::new(Op::Lte, to.floor()));
    } else if let Some(ceiling) = to.ceiling()? {
        all.push(Comparator::new(Op::Lt, ceiling));
    }
    Ok(Term {
        all,
        excluded: false,
    })
}

impl Constraint {
    /// Parses a constraint; `tool.constraint_invalid` when this fails.
    pub fn parse(raw: &str) -> Result<Self, ConstraintError> {
        if raw.trim().is_empty()
            || raw.len() > MAX_LEN
            || raw.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
        {
            return Err(bad("a constraint is 1 to 255 printable characters"));
        }
        let mut alternatives = Vec::new();
        // `||` and `|` both separate alternatives.
        for alternative in raw.replace("||", "|").split('|') {
            let alternative = alternative.trim();
            if alternative.is_empty() {
                return Err(bad("empty constraint alternative"));
            }
            if alternative.split_whitespace().any(|w| w == "-") {
                alternatives.push(vec![hyphen(alternative)?]);
                continue;
            }
            let joined = join_operators(alternative);
            let terms = joined
                .split([' ', ','])
                .filter(|t| !t.is_empty())
                .map(term)
                .collect::<Result<Vec<_>, _>>()?;
            if terms.is_empty() {
                return Err(bad("empty constraint group"));
            }
            alternatives.push(terms);
        }
        Ok(Self { alternatives })
    }

    /// Whether `version` (normalized) is inside the constraint.
    pub fn allows(&self, version: &Version) -> bool {
        self.alternatives
            .iter()
            .any(|group| group.iter().all(|t| t.matches(version)))
    }
}

/// Removes the spaces after an operator: `>= 1.2` is `>=1.2`.
fn join_operators(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut after_operator = false;
    for c in s.chars() {
        if after_operator && c.is_whitespace() {
            continue;
        }
        after_operator = matches!(c, '<' | '>' | '=' | '!' | '~' | '^');
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allows(constraint: &str, version: &str) -> bool {
        Constraint::parse(constraint)
            .unwrap()
            .allows(&normalize_semver(version).unwrap())
    }

    #[test]
    fn semver_normalizes_as_orbit_does() {
        assert_eq!(normalize_semver("v1.2").unwrap().to_string(), "1.2.0");
        assert_eq!(
            normalize_semver("1.2.3-rc.1+b5").unwrap().to_string(),
            "1.2.3-rc.1"
        );
        for bad in ["1", "01.2.3", "1.2.3.4", "1.2.3-", "1.2.3-01", "a.b.c", ""] {
            assert!(normalize_semver(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn debian_versions_compare_by_their_upstream_part() {
        let n = |raw| normalize_debian(raw).map(|v| v.to_string());
        assert_eq!(n("1:2.43.0-1ubuntu7").as_deref(), Some("2.43.0"));
        assert_eq!(n("8.5.0-2ubuntu10.6").as_deref(), Some("8.5.0"));
        assert_eq!(n("1.7.1-3build1").as_deref(), Some("1.7.1"));
        assert_eq!(n("2.11.7").as_deref(), Some("2.11.7"));
        assert_eq!(n("1.2.3-rc1-1").as_deref(), Some("1.2.3-rc1"));
        // A `+` in the upstream part, a bad epoch, or no SemVer upstream: not comparable.
        for bad in ["1.0+dfsg-1", "x:1.0-1", "9.6p1-3", "1.2~rc1-1", "20240101"] {
            assert_eq!(n(bad), None, "{bad}");
        }
    }

    /// A bound past `u64::MAX` is refused as an invalid constraint; it never panics or wraps to a range near zero.
    #[test]
    fn a_bound_past_the_largest_number_is_refused_not_wrapped() {
        let max = u64::MAX;
        for raw in [
            format!("^{max}"),
            format!("^{max}.0.0"),
            format!("^0.{max}"),
            format!("^0.0.{max}"),
            format!("~{max}"),
            format!("~1.{max}.0"),
            format!("{max}.x"),
            format!("1.{max}.x"),
            format!(">{max}.x"),
            format!("1.0.0 - {max}"),
        ] {
            let error = Constraint::parse(&raw).expect_err(&raw);
            assert!(error.0.contains("no successor"), "{raw}: {error:?}");
        }
        // The largest numbers still work where no successor is needed.
        assert!(allows(&format!(">={max}.0.0"), &format!("{max}.0.0")));
        assert!(allows(
            &format!("={max}.{max}.{max}"),
            &format!("{max}.{max}.{max}")
        ));
        assert!(allows(
            &format!("~{}.{max}", max - 1),
            &format!("{}.{max}.3", max - 1)
        ));
    }

    #[test]
    fn composer_ranges_match_as_orbit_matches_them() {
        assert!(allows("^1.2", "1.9.0"));
        assert!(!allows("^1.2", "2.0.0"));
        assert!(!allows("^1.2", "2.0.0-beta"));
        assert!(!allows("^1.2", "1.1.9"));
        assert!(allows("^0.3", "0.3.9"));
        assert!(!allows("^0.3", "0.4.0"));
        assert!(allows("~1.2", "1.9.0"));
        assert!(!allows("~1.2", "2.0.0"));
        assert!(allows("~1.2.3", "1.2.9"));
        assert!(!allows("~1.2.3", "1.3.0"));
        assert!(allows(">=1.2 <2", "1.5.0"));
        assert!(allows(">= 1.2, < 2", "1.5.0"));
        assert!(!allows(">=1.2 <2", "2.0.0-rc.1"));
        assert!(allows(">=1.2", "1.2.0-0"));
        assert!(allows("1.2.*", "1.2.7"));
        assert!(!allows("1.2.*", "1.3.0"));
        assert!(allows("1.x", "1.0.0"));
        assert!(allows("*", "0.0.1"));
        assert!(allows("1.2", "1.2.0"));
        assert!(!allows("1.2", "1.2.1"));
        assert!(allows("!=1.3", "1.2.0"));
        assert!(!allows("!=1.3", "1.3.0"));
        assert!(allows("^1 || ^3", "3.1.0"));
        assert!(allows("^1 | ^3", "1.1.0"));
        assert!(!allows("^1 || ^3", "2.1.0"));
        assert!(allows("1.0 - 2.0", "2.0.5"));
        assert!(!allows("1.0 - 2.0", "2.1.0"));
        assert!(allows("1.0.0 - 2.0.0", "2.0.0"));
        assert!(!allows("1.0.0 - 2.0.0", "2.0.1"));
        assert!(allows(">=1.0.0-beta", "1.0.0-beta.2"));
        assert!(allows(">1.2", "1.2.1"));
        assert!(allows("<=1.2", "1.2.0"));
        assert!(!allows("<=1.2", "1.2.1"));
    }

    #[test]
    fn malformed_constraints_are_refused() {
        for raw in [
            "",
            "  ",
            "^1 ||",
            "|| ^1",
            ">=",
            "foo",
            "1.2.3.4",
            "^1\n",
            "1.x.3",
            "1 - ",
            &"1".repeat(256),
        ] {
            assert!(Constraint::parse(raw).is_err(), "{raw:?}");
        }
    }
}
