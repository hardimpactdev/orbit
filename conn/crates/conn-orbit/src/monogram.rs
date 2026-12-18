//! The shared Project monogram, identity color and icon fallback rules.
//!
//! Desktop (`conn-app`'s `project_monogram`) and iPhone (`deriveProjectMonogram` in
//! `InboxView.swift`) each carried a copy of these rules. This module is the one copy both apps
//! read through `conn-ffi`, so a Project shows the same face on both.
//!
//! # Rules
//!
//! The name is NFKC-normalized first (iPhone's `precomposedStringWithCompatibilityMapping`), so a
//! full-width or compatibility form shows the same letters as its plain form.
//!
//! - **Monogram.** Split the name into words on every character that is not alphanumeric. No
//!   words gives `PR`. Otherwise take the first word's first character, then the first number
//!   after it in that word, else the last word's first character when there are several words,
//!   else the first word's last character. Uppercase both and keep at most two characters, so a
//!   letter that uppercases to two (`ß`) still fits the two-character badge.
//! - **Identity color.** Trim and lowercase the name (an empty one is `project`), then hash its
//!   characters with `index = (index * 31 + char) % 18` onto [`PROJECT_COLOR_ORDER`].
//! - **Icon face.** A Project's own icon wins. Without one it shows the monogram of its label
//!   (its name, else its slug) in that label's identity color.
//!
//! For ASCII names, and for every name already in NFKC form without letters whose uppercase
//! is longer, this matches both older copies exactly (`monogram_parity` below proves it). Where they
//! disagreed, the shared rule takes iPhone's normalization and lowercasing, and Desktop's
//! two-character cap.

use unicode_normalization::UnicodeNormalization;

use super::projects::{OrbitProjectIcon, ProjectIconColor};

/// The monogram shown when a name has no letters or digits.
pub const FALLBACK_MONOGRAM: &str = "PR";

/// The hashed color order, as `packages/shared/src/projectIdentity.ts` lists it.
pub const PROJECT_COLOR_ORDER: [ProjectIconColor; 18] = [
    ProjectIconColor::Gray,
    ProjectIconColor::Red,
    ProjectIconColor::Orange,
    ProjectIconColor::Amber,
    ProjectIconColor::Yellow,
    ProjectIconColor::Lime,
    ProjectIconColor::Green,
    ProjectIconColor::Emerald,
    ProjectIconColor::Teal,
    ProjectIconColor::Cyan,
    ProjectIconColor::Sky,
    ProjectIconColor::Blue,
    ProjectIconColor::Indigo,
    ProjectIconColor::Violet,
    ProjectIconColor::Purple,
    ProjectIconColor::Fuchsia,
    ProjectIconColor::Pink,
    ProjectIconColor::Rose,
];

/// The two-character uppercase monogram of `project_name`.
#[must_use]
pub fn project_monogram(project_name: &str) -> String {
    let normalized: String = project_name.nfkc().collect();
    let words: Vec<&str> = normalized
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let Some(first_word) = words.first() else {
        return FALLBACK_MONOGRAM.to_owned();
    };
    let mut glyphs = first_word.chars();
    let Some(first) = glyphs.next() else {
        return FALLBACK_MONOGRAM.to_owned();
    };
    let rest: Vec<char> = glyphs.collect();
    let second = rest
        .iter()
        .copied()
        .find(|c| c.is_numeric())
        .or_else(|| {
            if words.len() > 1 {
                words.last().and_then(|w| w.chars().next())
            } else {
                rest.last().copied()
            }
        })
        .unwrap_or(first);
    first
        .to_uppercase()
        .chain(second.to_uppercase())
        .take(2)
        .collect()
}

/// The color `project_name`'s monogram is drawn in.
#[must_use]
pub fn project_identity_color(project_name: &str) -> ProjectIconColor {
    let normalized: String = project_name.nfkc().collect();
    let lowered = normalized.trim().to_lowercase();
    let seed = if lowered.is_empty() {
        "project"
    } else {
        lowered.as_str()
    };
    let mut index: usize = 0;
    for ch in seed.chars() {
        index = (index * 31 + ch as usize) % PROJECT_COLOR_ORDER.len();
    }
    PROJECT_COLOR_ORDER[index]
}

/// What a Project's icon slot shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectIconFace {
    /// A Lucide icon in a Project icon color.
    Lucide {
        name: String,
        color: ProjectIconColor,
    },
    /// A single emoji.
    Emoji(String),
    /// One or two characters in a Project icon color: the Project's own monogram icon, or the
    /// fallback derived from its label.
    Monogram {
        text: String,
        color: ProjectIconColor,
    },
}

/// The label a Project's fallback face derives from: its display name, else its slug.
#[must_use]
pub fn project_label<'a>(name: &'a str, slug: &'a str) -> &'a str {
    if name.trim().is_empty() { slug } else { name }
}

/// The face a Project shows: its own `icon` when it has one, else the monogram of its label.
/// A cleared icon (`None`) falls back again, so clearing an icon never leaves the slot empty.
#[must_use]
pub fn project_icon_face(
    name: &str,
    slug: &str,
    icon: Option<&OrbitProjectIcon>,
) -> ProjectIconFace {
    match icon {
        Some(OrbitProjectIcon::Lucide { name, color }) => ProjectIconFace::Lucide {
            name: name.clone(),
            color: *color,
        },
        Some(OrbitProjectIcon::Emoji { emoji }) => ProjectIconFace::Emoji(emoji.clone()),
        Some(OrbitProjectIcon::Monogram { text, color }) => ProjectIconFace::Monogram {
            text: text.clone(),
            color: *color,
        },
        None => {
            let label = project_label(name, slug);
            ProjectIconFace::Monogram {
                text: project_monogram(label),
                color: project_identity_color(label),
            }
        }
    }
}

#[cfg(test)]
mod monogram_parity {
    //! The shared rules against faithful copies of both older implementations.

    use super::*;

    /// `conn-app/src/sidebar/mod.rs` `project_monogram`, verbatim.
    fn mac_monogram(project_name: &str) -> String {
        let words: Vec<&str> = project_name
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        let Some(first_word) = words.first() else {
            return "PR".to_owned();
        };
        let mut glyphs = first_word.chars();
        let Some(first) = glyphs.next() else {
            return "PR".to_owned();
        };
        let rest: Vec<char> = glyphs.collect();
        let second = rest
            .iter()
            .copied()
            .find(|c| c.is_numeric())
            .or_else(|| {
                if words.len() > 1 {
                    words.last().and_then(|w| w.chars().next())
                } else {
                    rest.last().copied()
                }
            })
            .unwrap_or(first);
        let mut out = String::with_capacity(2);
        for ch in first.to_uppercase().chain(second.to_uppercase()).take(2) {
            out.push(ch);
        }
        out
    }

    /// `conn-app/src/sidebar/mod.rs` `project_identity_color`, verbatim.
    fn mac_color(project_name: &str) -> ProjectIconColor {
        let trimmed = project_name.trim().to_ascii_lowercase();
        let seed = if trimmed.is_empty() {
            "project"
        } else {
            trimmed.as_str()
        };
        let mut index: usize = 0;
        for ch in seed.chars() {
            index = (index.wrapping_mul(31).wrapping_add(ch as usize)) % PROJECT_COLOR_ORDER.len();
        }
        PROJECT_COLOR_ORDER[index]
    }

    /// `InboxView.swift` `deriveProjectMonogram`, transcribed: NFKC, trim, split on
    /// non-alphanumerics, then `String([first, second]).uppercased()` without a length cap.
    fn ios_monogram(project_name: &str) -> String {
        let normalized: String = project_name.nfkc().collect();
        let words: Vec<&str> = normalized
            .trim()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        let Some(first_word) = words.first() else {
            return "PR".to_owned();
        };
        let chars: Vec<char> = first_word.chars().collect();
        let first = chars.first().copied().unwrap_or('P');
        let second = chars[1..]
            .iter()
            .copied()
            .find(|c| c.is_numeric())
            .or_else(|| {
                if words.len() > 1 {
                    words.last().and_then(|w| w.chars().next())
                } else {
                    chars.last().copied()
                }
            })
            .unwrap_or(first);
        [first, second].iter().collect::<String>().to_uppercase()
    }

    /// `InboxView.swift` `deriveProjectColor`'s palette index: NFKC, trim, lowercase, then the
    /// same hash over Unicode scalars.
    fn ios_color(project_name: &str) -> ProjectIconColor {
        let normalized: String = project_name.nfkc().collect();
        let seed = normalized.trim().to_lowercase();
        let seed = if seed.is_empty() { "project" } else { &seed };
        let mut index = 0usize;
        for scalar in seed.chars() {
            index = (index * 31 + scalar as usize) % 18;
        }
        PROJECT_COLOR_ORDER[index]
    }

    /// Names both older rules agree on.
    const SHARED: &[&str] = &[
        "render",
        "conn",
        "conn-gpui",
        "conn-server",
        "hello-rust",
        "orbit",
        "t3code",
        "a",
        "   ",
        "",
        "---",
        "Acme Rocket",
        "Acme  Rocket  Lab",
        "web2app",
        "x9",
        "9lives",
        "my_project",
        "  padded name  ",
        "café",
        "Ünïcode Project",
        "日本語プロジェクト",
        "Ω-mega",
        "orbit/conn",
        "UPPER lower",
        "🚀 launch",
    ];

    #[test]
    fn monogram_parity_matches_mac_and_iphone_where_they_agree() {
        let mut checked = 0;
        for name in SHARED {
            assert_eq!(mac_monogram(name), ios_monogram(name), "fixture {name:?}");
            assert_eq!(project_monogram(name), mac_monogram(name), "mac {name:?}");
            assert_eq!(
                project_monogram(name),
                ios_monogram(name),
                "iphone {name:?}"
            );
            checked += 1;
        }
        assert_eq!(checked, SHARED.len());
        assert!(checked > 20);
    }

    #[test]
    fn monogram_parity_keeps_the_desktop_golden_values() {
        for (name, expected) in [
            ("render", "RR"),
            ("conn", "CN"),
            ("conn-gpui", "CG"),
            ("conn-server", "CS"),
            ("hello-rust", "HR"),
            ("orbit", "OT"),
            ("t3code", "T3"),
            ("a", "AA"),
            ("   ", "PR"),
            ("Acme Rocket", "AR"),
            ("🚀 launch", "LH"),
        ] {
            assert_eq!(project_monogram(name), expected, "{name:?}");
        }
    }

    #[test]
    fn monogram_parity_identity_color_matches_both() {
        let mut checked = 0;
        for name in SHARED.iter().filter(|n| n.is_ascii()) {
            assert_eq!(
                project_identity_color(name),
                mac_color(name),
                "mac {name:?}"
            );
            assert_eq!(
                project_identity_color(name),
                ios_color(name),
                "ios {name:?}"
            );
            checked += 1;
        }
        for name in SHARED {
            assert_eq!(
                project_identity_color(name),
                ios_color(name),
                "ios {name:?}"
            );
        }
        assert!(checked > 15);
        assert_eq!(project_identity_color("conn"), ProjectIconColor::Yellow);
        assert_eq!(
            project_identity_color(""),
            project_identity_color("project")
        );
    }

    #[test]
    fn monogram_parity_settles_where_the_older_rules_disagreed() {
        // Full-width letters: iPhone normalized them, Desktop did not. NFKC wins.
        assert_eq!(mac_monogram("ＡＢＣ"), "ＡＣ");
        assert_eq!(ios_monogram("ＡＢＣ"), "AC");
        assert_eq!(project_monogram("ＡＢＣ"), "AC");
        // `ß` uppercases to two letters: Desktop capped at two, iPhone did not. The cap wins.
        assert_eq!(mac_monogram("ßeta"), "SS");
        assert_eq!(ios_monogram("ßeta"), "SSA");
        assert_eq!(project_monogram("ßeta"), "SS");
        // Non-ASCII uppercase: Desktop lowercased only ASCII for the color seed. iPhone wins.
        assert_eq!(project_identity_color("ÉCOLE"), ios_color("ÉCOLE"));
        assert_eq!(
            project_identity_color("ÉCOLE"),
            project_identity_color("école")
        );
    }

    #[test]
    fn monogram_parity_icon_face_prefers_the_icon_and_falls_back_to_the_label() {
        let rocket = OrbitProjectIcon::Lucide {
            name: "rocket".to_owned(),
            color: ProjectIconColor::Sky,
        };
        assert_eq!(
            project_icon_face("Acme", "acme", Some(&rocket)),
            ProjectIconFace::Lucide {
                name: "rocket".to_owned(),
                color: ProjectIconColor::Sky
            }
        );
        let emoji = OrbitProjectIcon::Emoji {
            emoji: "🚀".to_owned(),
        };
        assert_eq!(
            project_icon_face("Acme", "acme", Some(&emoji)),
            ProjectIconFace::Emoji("🚀".to_owned())
        );
        let own = OrbitProjectIcon::Monogram {
            text: "Zz".to_owned(),
            color: ProjectIconColor::Rose,
        };
        assert_eq!(
            project_icon_face("Acme", "acme", Some(&own)),
            ProjectIconFace::Monogram {
                text: "Zz".to_owned(),
                color: ProjectIconColor::Rose
            }
        );
        // Cleared icon: the name's monogram; a blank name: the slug's.
        assert_eq!(
            project_icon_face("conn", "ignored", None),
            ProjectIconFace::Monogram {
                text: "CN".to_owned(),
                color: ProjectIconColor::Yellow
            }
        );
        assert_eq!(
            project_icon_face("  ", "hello-rust", None),
            ProjectIconFace::Monogram {
                text: mac_monogram("hello-rust"),
                color: mac_color("hello-rust")
            }
        );
    }
}
