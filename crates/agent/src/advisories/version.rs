//! The order of versions as each ecosystem defines it.

use orbit_proto::{
    dependencies::Ecosystem,
    version::{self, normalize_semver},
};

/// A version that can be compared with others of its ecosystem.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Version {
    /// `0` in a range: before every version.
    First,
    Semver(version::Version),
    Composer(Composer),
}

impl Version {
    /// `None` for what has no place in the order, such as the branch `dev-main`.
    pub(super) fn parse(ecosystem: Ecosystem, raw: &str) -> Option<Self> {
        match ecosystem {
            Ecosystem::Composer => Composer::parse(raw).map(Self::Composer),
            Ecosystem::Npm | Ecosystem::Cargo => semver(raw).map(Self::Semver),
        }
    }

    /// A bound of a range, where `0` stands for the beginning.
    pub(super) fn bound(ecosystem: Ecosystem, raw: &str) -> Option<Self> {
        if raw == "0" {
            return Some(Self::First);
        }
        Self::parse(ecosystem, raw)
    }

    /// Whether `raw`, which parses, is no prerelease.
    pub(super) fn stable(&self, raw: &str) -> bool {
        match self {
            Self::First => false,
            Self::Semver(_) => !raw.split('+').next().unwrap_or(raw).contains('-'),
            Self::Composer(version) => version.stage >= Stage::Stable,
        }
    }
}

/// Some packages and advisories number releases in ways that SemVer does not allow, as `2026.04.1` or `3`. Those have a clear
/// place in the order too.
fn semver(raw: &str) -> Option<version::Version> {
    normalize_semver(raw).or_else(|| {
        let raw = raw.strip_prefix('v').unwrap_or(raw);
        let end = raw
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(raw.len());
        let (core, rest) = raw.split_at(end);
        let mut numbers: Vec<_> = core
            .split('.')
            .map(|number| match number.trim_start_matches('0') {
                "" if number.is_empty() => "",
                "" => "0",
                number => number,
            })
            .collect();
        if numbers.len() == 1 {
            numbers.push("0");
        }
        normalize_semver(&format!("{}{rest}", numbers.join(".")))
    })
}

/// A release as Composer normalizes it: up to four numbers, then a stage with its own numbers.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct Composer {
    numbers: [u64; 4],
    stage: Stage,
    counts: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Stage {
    Alpha,
    Beta,
    Candidate,
    Stable,
    Patch,
}

impl Composer {
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.to_ascii_lowercase();
        let raw = raw.strip_prefix('v').unwrap_or(&raw);
        let raw = raw.split('+').next()?;
        let end = raw
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(raw.len());
        let (core, stage) = raw.split_at(end);
        // `1.0.beta2` has the same separator before its stage.
        let core = if stage.is_empty() {
            core
        } else {
            core.strip_suffix('.').unwrap_or(core)
        };
        let mut numbers = [0; 4];
        for (place, number) in core.split('.').enumerate() {
            *numbers.get_mut(place)? = number.parse().ok()?;
        }
        let stage = stage.strip_prefix(['-', '_']).unwrap_or(stage);
        let letters = stage
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(stage.len());
        let (name, counts) = stage.split_at(letters);
        let stage = match name {
            "" if counts.is_empty() => Stage::Stable,
            "stable" => Stage::Stable,
            "a" | "alpha" => Stage::Alpha,
            "b" | "beta" => Stage::Beta,
            "rc" => Stage::Candidate,
            "p" | "pl" | "patch" => Stage::Patch,
            _ => return None,
        };
        let counts = counts.strip_prefix(['.', '-']).unwrap_or(counts);
        let counts = if counts.is_empty() {
            Vec::new()
        } else {
            counts
                .split(['.', '-'])
                .map(|count| count.parse().ok())
                .collect::<Option<_>>()?
        };
        Some(Self {
            numbers,
            stage,
            counts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_orders_stages_patches_and_four_numbers() {
        let ordered = [
            "1.0.0-alpha1",
            "1.0.0-alpha.2",
            "1.0.0-beta",
            "1.0.0-beta1",
            "1.0.0-RC1",
            "1.0.0-rc.10",
            "v1.0",
            "1.0.0-p1",
            "1.0.0-patch2",
            "1.0.0.1",
            "1.0.1",
            "1.10.0",
            "2024.01.05",
        ];
        let parsed: Vec<_> = ordered
            .iter()
            .map(|raw| Version::parse(Ecosystem::Composer, raw).expect(raw))
            .collect();
        for pair in parsed.windows(2) {
            assert!(pair[0] < pair[1], "{pair:?}");
        }
        assert_eq!(
            Version::parse(Ecosystem::Composer, "1.0.0+build"),
            Version::parse(Ecosystem::Composer, "v1")
        );
        for raw in [
            "dev-main",
            "2.x-dev",
            "1.0.0-beta1-dev",
            "1.2.3.4.5",
            "1..2",
            "1.0.0-nightly",
            "1.0.0-5",
            "99999999999999999999.0",
            "",
        ] {
            assert_eq!(Version::parse(Ecosystem::Composer, raw), None, "{raw}");
        }
    }

    #[test]
    fn numbers_outside_of_semver_have_their_place_in_the_order() {
        let ordered = [
            "0.301.3",
            "3",
            "3.0.1",
            "2026.03.9",
            "2026.04.1",
            "2026.4.2",
        ];
        let parsed: Vec<_> = ordered
            .iter()
            .map(|raw| Version::parse(Ecosystem::Npm, raw).expect(raw))
            .collect();
        for pair in parsed.windows(2) {
            assert!(pair[0] < pair[1], "{pair:?}");
        }
        for raw in ["", "main", "1..2", "1.2.3.4", "01.x", "workspace:*"] {
            assert_eq!(Version::parse(Ecosystem::Npm, raw), None, "{raw}");
        }
    }

    #[test]
    fn a_stable_release_has_no_prerelease_part() {
        for (ecosystem, raw, stable) in [
            (Ecosystem::Npm, "1.0.0", true),
            (Ecosystem::Cargo, "1.0.0+build-7", true),
            (Ecosystem::Npm, "1.0.0-rc.1", false),
            (Ecosystem::Composer, "1.0.0-p1", true),
            (Ecosystem::Composer, "1.0.0-RC1", false),
        ] {
            let version = Version::parse(ecosystem, raw).expect(raw);
            assert_eq!(version.stable(raw), stable, "{raw}");
        }
    }
}
