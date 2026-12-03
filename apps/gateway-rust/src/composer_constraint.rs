//! Composer version requirements evaluated against Orbit's stable PHP release candidates.

use std::{cmp::Ordering, sync::LazyLock};

use pcre2::bytes::Regex;

const MODIFIER: &str = r"[._-]?(?:(?P<stability>stable|beta|b|RC|alpha|a|patch|pl|p)(?:[.-]?\d+)*+)?(?P<dev>[.-]?dev)?";
const NUMBERS: &str =
    r"(?P<major>\d++)(?:\.(?P<minor>\d++))?(?:\.(?P<patch>\d++))?(?:\.(?P<build>\d++))?";
const STABILITIES: &str = "stable|RC|beta|alpha|dev";

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant Composer constraint grammar")
}

static OR: LazyLock<Regex> = LazyLock::new(|| regex(r"\s*\|\|?\s*"));
static AND: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?<!^|as|[=>< ,]) *(?<!-)[, ](?!-) *(?!,|as|$)"));
static ALIAS: LazyLock<Regex> = LazyLock::new(|| regex(r"^([^,\s]++) ++as ++([^,\s]++)$"));
static FLAG: LazyLock<Regex> =
    LazyLock::new(|| regex(&format!(r"(?i)^([^,\s]*?)@({STABILITIES})$")));
static REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^(dev-[^,\s@]+?|[^,\s@]+?\.x-dev)#.+$"));
static MATCH_ALL: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)^v?[x*](\.[x*])*$"));
static WILDCARD: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^v?(\d++)(?:\.(\d++))?(?:\.(\d++))?(?:\.[x*])++$"));
static HYPHEN: LazyLock<Regex> = LazyLock::new(|| regex(r"^(\S+) +- +(\S+)$"));
static COMPARATOR: LazyLock<Regex> = LazyLock::new(|| regex(r"^(<>|!=|>=?|<=?|==?)?\s*(.*)$"));
static RANGE: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r"(?i)^v?{NUMBERS}(?:{MODIFIER}|\.(?P<branch>[x*][.-]?dev))(?:\+[^\s]+)?$"
    ))
});
static NUMERIC: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r"(?i)^v?{}{MODIFIER}$",
        NUMBERS.replacen("\\d++", "\\d{1,5}+", 1)
    ))
});
static DATE: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r"(?i)^v?(\d{{4}}(?:[.:-]?\d{{2}}){{1,6}}(?:[.:-]?\d{{1,3}}){{0,2}}){MODIFIER}$"
    ))
});
static BRANCH: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)^v?(\d++)(?:\.(\d++|[x*]))?(?:\.(\d++|[x*]))?(?:\.(\d++|[x*]))?[.-]?dev$")
});
static BRANCH_RECOVERY: LazyLock<Regex> = LazyLock::new(|| regex(r"^[0-9a-zA-Z./-]+-dev$"));
static EXPLICIT_MODIFIER: LazyLock<Regex> = LazyLock::new(|| regex(&format!(r"(?i)-{MODIFIER}$")));

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConstraintError {
    Invalid,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Compatibility {
    pub(crate) php84: bool,
    pub(crate) php85: bool,
}

impl Compatibility {
    pub(crate) fn select(self) -> Result<&'static str, ConstraintError> {
        if self.php85 {
            Ok("8.5")
        } else if self.php84 {
            Ok("8.4")
        } else {
            Err(ConstraintError::Unsupported)
        }
    }
}

pub(crate) fn select(requirement: Option<&str>) -> Result<&'static str, ConstraintError> {
    match requirement {
        None => Ok("8.5"),
        Some(requirement) => compatibility(requirement)?.select(),
    }
}

pub(crate) fn compatibility(requirement: &str) -> Result<Compatibility, ConstraintError> {
    if requirement.is_empty()
        || requirement.len() > 255
        || requirement.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(ConstraintError::Invalid);
    }

    let mut matched = [false; 2];
    for group in split(&OR, requirement.trim_matches(' '))? {
        let mut group_matched = [true; 2];
        // Parse the entire requirement even if an earlier alternative matches.
        for term in split(&AND, group)? {
            let term_matched = matches_term(term)?;
            for index in 0..2 {
                group_matched[index] &= term_matched[index];
            }
        }
        for index in 0..2 {
            matched[index] |= group_matched[index];
        }
    }
    Ok(Compatibility {
        php84: matched[0],
        php85: matched[1],
    })
}

fn split<'a>(pattern: &Regex, input: &'a str) -> Result<Vec<&'a str>, ConstraintError> {
    let mut result = Vec::new();
    let mut start = 0;
    for separator in pattern.find_iter(input.as_bytes()) {
        let separator = separator.map_err(|_| ConstraintError::Invalid)?;
        result.push(&input[start..separator.start()]);
        start = separator.end();
    }
    result.push(&input[start..]);
    Ok(result)
}

fn captures<'a>(pattern: &Regex, input: &'a str) -> Option<pcre2::bytes::Captures<'a>> {
    pattern.captures(input.as_bytes()).ok().flatten()
}

fn group<'a>(matched: &pcre2::bytes::Captures<'a>, index: usize) -> Option<&'a str> {
    matched
        .get(index)
        .and_then(|part| std::str::from_utf8(part.as_bytes()).ok())
}

fn named<'a>(matched: &pcre2::bytes::Captures<'a>, key: &str) -> Option<&'a str> {
    matched
        .name(key)
        .and_then(|part| std::str::from_utf8(part.as_bytes()).ok())
}

fn matches_term(mut term: &str) -> Result<[bool; 2], ConstraintError> {
    if let Some(alias) = captures(&ALIAS, term) {
        term = group(&alias, 1).ok_or(ConstraintError::Invalid)?;
    }
    let mut flag = None;
    if let Some(stability) = captures(&FLAG, term) {
        term = group(&stability, 1).ok_or(ConstraintError::Invalid)?;
        if term.is_empty() {
            term = "*";
        }
        flag = group(&stability, 2).filter(|flag| *flag != "stable");
    }
    if let Some(reference) = captures(&REFERENCE, term) {
        term = group(&reference, 1).ok_or(ConstraintError::Invalid)?;
    }
    if captures(&MATCH_ALL, term).is_some() {
        return Ok([true; 2]);
    }
    if let Some((operator, version)) = term.split_at_checked(1)
        && matches!(operator, "^" | "~")
    {
        let parsed = range_version(version)?;
        let position = if operator == "~" {
            (parsed.precision.saturating_sub(1)).max(1)
        } else if parsed.parts[0] != 0 || parsed.precision == 1 {
            1
        } else if parsed.parts[1] != 0 || parsed.precision == 2 {
            2
        } else {
            3
        };
        return Ok(between(parsed.lower(), parsed.upper(position), false));
    }
    if let Some(wildcard) = captures(&WILDCARD, term) {
        let parts = [
            group(&wildcard, 1),
            group(&wildcard, 2),
            group(&wildcard, 3),
            None,
        ];
        let version = Version {
            precision: parts.iter().flatten().count(),
            parts: parts.map(number),
            rank: Rank::Dev,
            explicit: true,
        };
        return Ok(between(version, version.upper(version.precision), false));
    }
    if let Some(range) = captures(&HYPHEN, term) {
        let from = range_version(group(&range, 1).ok_or(ConstraintError::Invalid)?)?;
        let to = range_version(group(&range, 2).ok_or(ConstraintError::Invalid)?)?;
        let inclusive = to.precision >= 3 || to.explicit;
        let upper = if inclusive {
            to
        } else {
            to.upper(to.precision)
        };
        return Ok(between(from.lower(), upper, inclusive));
    }

    let comparator = captures(&COMPARATOR, term).ok_or(ConstraintError::Invalid)?;
    let op = group(&comparator, 1).unwrap_or("=");
    // An unrecognized operator cannot be recovered as a branch suffix.
    let raw = group(&comparator, 2)
        .ok_or(ConstraintError::Invalid)?
        .trim_matches(' ');
    let Some(mut version) = numeric_version(raw)? else {
        return Ok([matches!(op, "!=" | "<>"); 2]);
    };
    if matches!(op, "=" | "==") {
        return Ok(compare(version, Ordering::is_eq));
    }
    if let Some(flag) = flag.filter(|_| version.rank == Rank::Stable) {
        version.rank = Rank::from_modifier(flag);
    } else if matches!(op, "<" | ">=")
        && version.rank == Rank::Stable
        && captures(&EXPLICIT_MODIFIER, raw).is_none()
    {
        version.rank = Rank::Dev;
    }
    Ok(match op {
        "!=" | "<>" => compare(version, Ordering::is_ne),
        "<" => compare(version, Ordering::is_lt),
        "<=" => compare(version, Ordering::is_le),
        ">" => compare(version, Ordering::is_gt),
        ">=" => compare(version, Ordering::is_ge),
        _ => return Err(ConstraintError::Invalid),
    })
}

/// Only the ordering relative to a stable version of the same four-part number
/// matters here. Prerelease numbers do not affect that ordering.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Rank {
    Unknown,
    Dev,
    Prerelease,
    Stable,
    Patch,
}

impl Rank {
    fn from_modifier(modifier: &str) -> Self {
        match modifier.to_ascii_lowercase().as_str() {
            "dev" => Self::Dev,
            "a" | "alpha" | "b" | "beta" | "rc" => Self::Prerelease,
            "p" | "pl" | "patch" => Self::Patch,
            // An exact lower-case stable suffix is stripped by normalize.
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy)]
struct Version {
    parts: [u128; 4],
    precision: usize,
    rank: Rank,
    explicit: bool,
}

impl Version {
    fn lower(mut self) -> Self {
        if !self.explicit {
            self.rank = Rank::Dev;
        }
        self
    }

    fn upper(mut self, position: usize) -> Self {
        self.parts[position..].fill(0);
        self.parts[position - 1] = self.parts[position - 1].saturating_add(1);
        self.rank = Rank::Dev;
        self
    }
}

fn number(value: Option<&str>) -> u128 {
    value.map_or(0, |value| value.parse::<u128>().unwrap_or(u128::MAX))
}

fn numeric_version(raw: &str) -> Result<Option<Version>, ConstraintError> {
    if raw
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("dev-"))
        || matches!(raw, "master" | "trunk" | "default")
    {
        return Ok(None);
    }
    let without_build = raw
        .split_once('+')
        .filter(|(version, build)| {
            !version.is_empty()
                && !version.contains(',')
                && !build.is_empty()
                && !version.bytes().any(|c| c.is_ascii_whitespace())
                && !build.bytes().any(|c| c.is_ascii_whitespace())
        })
        .map_or(raw, |(version, _)| version);
    if let Some(version) = captures(&NUMERIC, without_build) {
        return Ok(Some(from_numbers(&version)));
    }
    if let Some(date) = captures(&DATE, without_build) {
        let parts = group(&date, 1).ok_or(ConstraintError::Invalid)?;
        let mut version = from_numbers(&date);
        for (index, part) in parts.split(['.', ':', '-']).take(4).enumerate() {
            version.parts[index] = number(Some(part));
        }
        return Ok(Some(version));
    }
    if let Some(branch) = captures(&BRANCH, without_build) {
        let parts = [1, 2, 3, 4].map(|index| group(&branch, index));
        return Ok(Some(Version {
            parts: parts.map(|part| match part {
                None | Some("*" | "x" | "X") => 9_999_999,
                digit => number(digit),
            }),
            precision: parts.iter().flatten().count(),
            rank: Rank::Dev,
            explicit: true,
        }));
    }
    if captures(&BRANCH_RECOVERY, raw).is_some() {
        return Ok(None);
    }
    Err(ConstraintError::Invalid)
}

fn from_numbers(parsed: &pcre2::bytes::Captures<'_>) -> Version {
    let parts = ["major", "minor", "patch", "build"].map(|key| named(parsed, key));
    let modifier = named(parsed, "stability");
    Version {
        parts: parts.map(number),
        precision: parts.iter().flatten().count(),
        explicit: modifier.is_some() || named(parsed, "dev").is_some(),
        rank: match modifier {
            Some("stable") => Rank::Stable,
            Some(modifier) => Rank::from_modifier(modifier),
            None if named(parsed, "dev").is_some() => Rank::Dev,
            None => Rank::Stable,
        },
    }
}

fn range_version(raw: &str) -> Result<Version, ConstraintError> {
    let parsed = captures(&RANGE, raw).ok_or(ConstraintError::Invalid)?;
    let mut version = numeric_version(raw)?.ok_or(ConstraintError::Invalid)?;
    version.precision =
        from_numbers(&parsed).precision + usize::from(named(&parsed, "branch").is_some());
    Ok(version)
}

fn compare(bound: Version, accepts: impl Fn(Ordering) -> bool) -> [bool; 2] {
    [4, 5].map(|minor| accepts(([8, minor, 0, 0], Rank::Stable).cmp(&(bound.parts, bound.rank))))
}

fn between(low: Version, high: Version, inclusive: bool) -> [bool; 2] {
    let lower = compare(low, Ordering::is_ge);
    let upper = compare(high, |ordering| {
        ordering.is_lt() || inclusive && ordering.is_eq()
    });
    [lower[0] && upper[0], lower[1] && upper[1]]
}

#[cfg(test)]
mod tests;
