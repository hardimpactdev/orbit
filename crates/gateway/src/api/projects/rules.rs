//! Validation rules shared by the Project and project process handlers, ported from
//! Orbit's GitRepositoryOrigin, GitRepositoryIdentity, GitBranchName, ProjectRoot,
//! RelativeWebRoot, ProjectCode and GitHubRepository.

use std::str::FromStr;

use serde_json::Value;

use crate::api::ApiError;

pub const GITHUB_APP: &str = "github_app";
pub const GH_CLI: &str = "gh_cli";

/// Collects field errors and answers them as one `validation.failed` with per-field `details`.
#[derive(Default)]
pub struct Errors(Vec<(String, String)>);

impl Errors {
    pub fn add(&mut self, field: impl Into<String>, message: impl Into<String>) {
        self.0.push((field.into(), message.into()));
    }

    /// The member as a string; adds an error when it is missing or not a string.
    pub fn required_str<'a>(&mut self, field: &str, v: &'a Option<Value>) -> Option<&'a str> {
        match v {
            None => {
                self.add(field, "is required");
                None
            }
            Some(v) => self.string(field, v),
        }
    }

    /// The member as a string, or `Some(None)` for `null`, when present; adds an error when it
    /// is neither.
    pub fn nullable_str<'a>(
        &mut self,
        field: &str,
        v: &'a Option<Value>,
    ) -> Option<Option<&'a str>> {
        match v {
            None => None,
            Some(Value::Null) => Some(None),
            Some(v) => self.string(field, v).map(Some),
        }
    }

    /// The member as a string when present; adds an error when it is not a string.
    pub fn optional_str<'a>(&mut self, field: &str, v: &'a Option<Value>) -> Option<&'a str> {
        v.as_ref().and_then(|v| self.string(field, v))
    }

    fn string<'a>(&mut self, field: &str, v: &'a Value) -> Option<&'a str> {
        let s = v.as_str();
        if s.is_none() {
            self.add(field, "must be a string");
        }
        s
    }

    pub fn parse<T: FromStr<Err = String>>(&mut self, field: &str, s: &str) -> Option<T> {
        s.parse().map_err(|m| self.add(field, m)).ok()
    }

    pub fn finish(self) -> Result<(), ApiError> {
        if self.0.is_empty() {
            return Ok(());
        }
        Err(ApiError::validation_errors(self.0))
    }
}

/// The most bytes a Project's instructions hold: Orbit's limit for a Project's agent
/// instructions (32 KiB), which keeps them small enough to carry to every copy of the Project.
pub const INSTRUCTIONS_MAX_BYTES: usize = 32 * 1024;

/// Why `instructions` are refused, or `None` when they are 1 to 32 KiB of text with no control
/// character other than a tab or a line end.
pub fn instructions_problem(s: &str) -> Option<String> {
    if s.is_empty() || s.len() > INSTRUCTIONS_MAX_BYTES {
        return Some(format!(
            "must be 1 to {INSTRUCTIONS_MAX_BYTES} bytes; send null to clear them"
        ));
    }
    if s.chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return Some(
            "must be text without control characters other than tabs and line ends".into(),
        );
    }
    None
}

/// Adds an error when `instructions` break [`instructions_problem`]'s rules.
pub fn check_instructions(e: &mut Errors, s: &str) -> bool {
    match instructions_problem(s) {
        Some(m) => {
            e.add("instructions", m);
            false
        }
        None => true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectType {
    Monorepo,
    LaravelApp,
    SymfonyApp,
    LaravelPackage,
    NodePackage,
    Generic,
}

impl ProjectType {
    const ALL: [Self; 6] = [
        Self::Monorepo,
        Self::LaravelApp,
        Self::SymfonyApp,
        Self::LaravelPackage,
        Self::NodePackage,
        Self::Generic,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Monorepo => "monorepo",
            Self::LaravelApp => "laravel-app",
            Self::SymfonyApp => "symfony-app",
            Self::LaravelPackage => "laravel-package",
            Self::NodePackage => "node-package",
            Self::Generic => "generic",
        }
    }

    /// A generic Project holds no repository, so it has no branch, checkout or Instance.
    pub fn has_repository(self) -> bool {
        self != Self::Generic
    }

    fn is_package(self) -> bool {
        matches!(self, Self::LaravelPackage | Self::NodePackage)
    }
}

impl FromStr for ProjectType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|t| t.as_str() == s)
            .ok_or_else(|| {
                let names: Vec<_> = Self::ALL.iter().map(|t| t.as_str()).collect();
                format!("must be one of {}", names.join(", "))
            })
    }
}

/// `alpha_dash:ascii`, at most 63.
pub fn valid_slug(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn valid_code(s: &str) -> bool {
    s.len() == 3 && s.bytes().all(|b| b.is_ascii_uppercase())
}

/// The slug's first three letters (padded with X), or else the first free code from AAA.
pub fn suggest_code(slug: &str, used: &[String]) -> Option<String> {
    let mut preferred: String = slug
        .chars()
        .filter(char::is_ascii_alphabetic)
        .map(|c| c.to_ascii_uppercase())
        .take(3)
        .collect();
    while preferred.len() < 3 {
        preferred.push('X');
    }
    let taken = |c: &str| used.iter().any(|u| u == c);
    if !taken(&preferred) {
        return Some(preferred);
    }
    (0..26u32 * 26 * 26)
        .map(|i| {
            [i / 676, (i % 676) / 26, i % 26]
                .iter()
                .map(|&n| char::from(b'A' + n as u8))
                .collect::<String>()
        })
        .find(|c| !taken(c))
}

/// The SSH spellings of a `github.com` origin and the https origin each stands for. Orbit clones GitHub over https
/// only (its `url.https://github.com/.insteadOf` rewrite), so a Project stores the https form.
const GITHUB_SSH: [&str; 2] = ["git@github.com:", "ssh://git@github.com/"];
const GITHUB_HTTPS: &str = "https://github.com/";

/// A plain https Git origin, as the agent's fetch takes it: `https://host[:port]/path` with no user information,
/// query, fragment, percent sign, whitespace or control character, at most 2048 bytes.
pub fn valid_origin(r: &str) -> bool {
    let Some((host, path)) = r
        .strip_prefix("https://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    r.len() <= 2048
        && !host.is_empty()
        && !path.is_empty()
        && !r.contains(['@', '?', '#', '%'])
        && !r.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The origin as the Project stores it: a `github.com` SSH origin becomes its https form; any other origin stays
/// as sent. `None` unless the result is a [`valid_origin`].
pub fn normalize_origin(r: &str) -> Option<String> {
    let origin = GITHUB_SSH
        .iter()
        .find_map(|p| r.strip_prefix(p))
        .map_or_else(|| r.to_owned(), |path| format!("{GITHUB_HTTPS}{path}"));
    valid_origin(&origin).then_some(origin)
}

/// The stored form of `r` (see [`normalize_origin`]); adds an error when there is none.
pub fn check_repository(e: &mut Errors, r: &str) -> Option<String> {
    let origin = normalize_origin(r);
    if origin.is_none() {
        e.add(
            "repository_url",
            "must be an https Git origin without credentials, or a github.com SSH origin, at most 2048 characters",
        );
    }
    origin
}

/// `host/path` with the host lowercased and a trailing `.git` dropped: the same
/// repository however its origin is spelled. `r` must be a valid origin.
pub fn repository_identity(r: &str) -> String {
    let rest = r.strip_prefix("https://").expect("valid origin");
    let (authority, path) = rest.split_once('/').expect("valid origin");
    let host = authority.split(':').next().unwrap_or_default();
    let path = path.trim_matches('/');
    let path = path
        .strip_suffix(".git")
        .unwrap_or(path)
        .trim_end_matches('/');
    format!("{}/{path}", host.to_lowercase())
}

/// A stored `github.com` origin with an owner and a repository name.
pub fn is_github_origin(r: &str) -> bool {
    let Some(rest) = r.strip_prefix(GITHUB_HTTPS) else {
        return false;
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let Some((owner, name)) = rest.split_once('/') else {
        return false;
    };
    let owner_ok = (1..=39).contains(&owner.len())
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let name_ok = (1..=100).contains(&name.len())
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    owner_ok && name_ok
}

pub fn check_source_access<'a>(e: &mut Errors, a: &'a str) -> Option<&'a str> {
    if a == GITHUB_APP || a == GH_CLI {
        Some(a)
    } else {
        e.add("source_access", "must be github_app or gh_cli");
        None
    }
}

/// Git ref syntax for a branch name, at most 255 bytes (shared with the agent via
/// [`orbit_proto::is_valid_branch`]).
pub fn valid_branch(b: &str) -> bool {
    orbit_proto::is_valid_branch(b)
}

pub fn check_branch(e: &mut Errors, b: &str) -> bool {
    let ok = valid_branch(b);
    if !ok {
        e.add("default_branch", "is not a valid Git branch name");
    }
    ok
}

/// `.` for a package type, else a normalized relative path of letters, digits, `.`, `_`
/// and `-` segments, at most 255.
pub fn valid_root(r: &str, kind: ProjectType) -> bool {
    (kind.is_package() && r == ".") || valid_web_root(r)
}

/// A normalized relative path of letters, digits, `.`, `_` and `-` segments, at most 255: a
/// root a Route can serve (Orbit's `RelativeWebRoot`).
pub fn valid_web_root(r: &str) -> bool {
    !r.is_empty()
        && r.len() <= 255
        && r.split('/').all(|s| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

pub fn check_root(e: &mut Errors, r: &str, kind: ProjectType) -> bool {
    let ok = valid_root(r, kind);
    if !ok {
        e.add(
            "root",
            if r == "." {
                format!(
                    "the root . is not valid for a {} Project; send a web root such as public",
                    kind.as_str()
                )
            } else {
                "must be a normalized relative Project path".to_owned()
            },
        );
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions() {
        for ok in [
            "# Orbit\n\nRun `cargo test`.\r\n\tIndented.",
            "ü",
            &"a".repeat(INSTRUCTIONS_MAX_BYTES),
        ] {
            assert_eq!(instructions_problem(ok), None, "{ok}");
        }
        for bad in [
            String::new(),
            "a".repeat(INSTRUCTIONS_MAX_BYTES + 1),
            // Counted in bytes: 16 Ki two-byte characters plus one.
            "ü".repeat(INSTRUCTIONS_MAX_BYTES / 2 + 1),
            "bell\u{7}".into(),
            "nul\0".into(),
            "escape\u{1b}[0m".into(),
        ] {
            assert!(instructions_problem(&bad).is_some(), "{bad:?}");
        }
    }

    #[test]
    fn origins() {
        for ok in [
            "https://github.com/acme/app.git",
            "https://git.example.com:8443/team/app",
        ] {
            assert!(valid_origin(ok), "{ok}");
            assert_eq!(normalize_origin(ok).as_deref(), Some(ok));
        }
        for bad in [
            "",
            "http://github.com/acme/app",
            "https://user:pw@github.com/acme/app",
            "https://user@github.com/acme/app",
            "https://github.com/acme/app?x=1",
            "https://github.com/acme/app#x",
            "https://github.com/acme/%61pp",
            "https://github.com",
            "https://github.com/",
            "https://github.com/acme/my app",
            "/srv/repo",
            // SSH origins no Instance can clone: the agent fetches over https only.
            "git@gitlab.com:acme/app.git",
            "ssh://git@gitlab.com/acme/app",
            "ssh://deploy@github.com/acme/app",
            "git@github.com:",
        ] {
            assert_eq!(normalize_origin(bad), None, "{bad}");
        }
        assert!(normalize_origin(&format!("https://github.com/{}", "a".repeat(2030))).is_none());
    }

    #[test]
    fn github_ssh_origins_become_https() {
        assert_eq!(
            normalize_origin("git@github.com:acme/app.git").as_deref(),
            Some("https://github.com/acme/app.git")
        );
        assert_eq!(
            normalize_origin("ssh://git@github.com/acme/app").as_deref(),
            Some("https://github.com/acme/app")
        );
    }

    #[test]
    fn identity_ignores_spelling() {
        let a = repository_identity("https://GitHub.com/acme/app.git");
        let b = repository_identity(&normalize_origin("git@github.com:acme/app").unwrap());
        let c = repository_identity(&normalize_origin("ssh://git@github.com/acme/app/").unwrap());
        assert_eq!(a, "github.com/acme/app");
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(
            repository_identity("https://git.example.com:8443/team/app"),
            "git.example.com/team/app"
        );
    }

    #[test]
    fn github_origins() {
        assert!(is_github_origin("https://github.com/acme/app.git"));
        assert!(is_github_origin("https://github.com/acme/app/"));
        assert!(!is_github_origin("https://gitlab.com/acme/app"));
        assert!(!is_github_origin("https://github.com/acme"));
    }

    #[test]
    fn branches() {
        for ok in [
            "main",
            "release/1.2",
            "feature-x",
            "release/2.0+lts",
            "dependabot/npm_and_yarn/@types/node-20",
            "fix/#123",
            "feature/café",
        ] {
            assert!(valid_branch(ok), "{ok}");
        }
        for bad in [
            "",
            "HEAD",
            "@",
            "-x",
            "a..b",
            "a@{1}",
            "a.",
            "a b",
            "a~1",
            "a/.b",
            "a.lock",
            "a.LOCK",
            "a.lock/b",
            "a//b",
        ] {
            assert!(!valid_branch(bad), "{bad}");
        }
        assert!(!valid_branch(&"b".repeat(256)));
    }

    #[test]
    fn roots() {
        assert!(valid_root("public", ProjectType::LaravelApp));
        assert!(valid_root("apps/web/public", ProjectType::Monorepo));
        assert!(valid_root(".", ProjectType::NodePackage));
        assert!(!valid_root(".", ProjectType::LaravelApp));
        for bad in ["", "/public", "public/", "a//b", "a/../b", "a b"] {
            assert!(!valid_root(bad, ProjectType::LaravelApp), "{bad}");
        }
    }

    #[test]
    fn codes() {
        assert_eq!(suggest_code("orbit-gateway", &[]).unwrap(), "ORB");
        assert_eq!(suggest_code("a1", &[]).unwrap(), "AXX");
        assert_eq!(suggest_code("orbit", &["ORB".into()]).unwrap(), "AAA");
        assert_eq!(
            suggest_code("orbit", &["ORB".into(), "AAA".into()]).unwrap(),
            "AAB"
        );
        assert!(valid_code("ABC"));
        assert!(!valid_code("AB"));
        assert!(!valid_code("abc"));
    }

    #[test]
    fn slugs() {
        assert!(valid_slug("my_app-2"));
        assert!(!valid_slug(""));
        assert!(!valid_slug("my.app"));
        assert!(!valid_slug(&"a".repeat(64)));
    }
}
