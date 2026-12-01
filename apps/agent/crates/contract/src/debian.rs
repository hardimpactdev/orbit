//! Dpkg status fields shared by the package observer and executor.
/// A package stanza in the dpkg database.
#[derive(Debug)]
pub struct StatusRow<'a> {
    /// Unqualified binary package name.
    pub name: &'a str,
    /// Selection, error and installation state as stored by dpkg.
    pub status: &'a str,
    /// Raw Debian version including epoch and revision.
    pub version: Option<&'a str>,
}

impl<'a> StatusRow<'a> {
    /// An installed coordinate and its hold state.
    pub fn installed(&self) -> Option<(&'a str, bool)> {
        let held = match self.status {
            "hold ok installed" => true,
            "install ok installed" => false,
            _ => return None,
        };
        Some((self.version?, held))
    }
}

/// Iterate named package stanzas without treating a partial installation as installed.
pub fn status_rows(text: &str) -> impl Iterator<Item = StatusRow<'_>> {
    text.split("\n\n").filter_map(|stanza| {
        let field = |key| stanza.lines().find_map(|line| line.strip_prefix(key));
        Some(StatusRow {
            name: field("Package: ")?,
            status: field("Status: ").unwrap_or(""),
            version: field("Version: "),
        })
    })
}

/// The exact name grammar of the Gateway APT manager; no architecture qualifiers or expressions.
pub fn valid_package(name: &str) -> bool {
    (2..=128).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+.-".contains(&b))
        && name.bytes().any(|b| b.is_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_names_match_gateway_apt_admission() {
        for name in ["proof-coordinate", "a+b", "a.", &"p".repeat(128)] {
            assert!(valid_package(name), "{name}");
        }
        for name in [
            "a",
            "00",
            "-option",
            "a b",
            "a:amd64",
            "*.deb",
            "../sample",
            "UPPER",
            &"p".repeat(129),
        ] {
            assert!(!valid_package(name), "{name}");
        }
    }
}
