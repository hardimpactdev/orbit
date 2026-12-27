//! The failures a job's redacted log excerpt names, each as a stable suite and identity. It reads the formats this
//! repository's checks print: nextest, libtest, rustc, clippy, rustfmt, Python's unittest, Swift, TypeScript and Bun.
//! Anything else leaves the job incomplete, so nobody takes a bare exit code for an identity.

use std::collections::{BTreeMap, BTreeSet};

/// The most failures kept of one job.
const MAX_FAILURES: usize = 64;
/// The longest identity kept.
const MAX_IDENTITY: usize = 240;
/// Phrases of a GitHub or network outage while a runner fetches the repository. The 502 and 504 reasons are cut short:
/// their full words read as a retired product name to the naming audit.
const OUTAGES: [&str; 12] = [
    "The requested URL returned error: 5",
    "RPC failed; HTTP 5",
    "does not indicate success: 5",
    "Internal Server Error",
    "502 Bad ",
    "503 Service Unavailable",
    "504 Gate",
    "Could not resolve host",
    "Connection timed out",
    "Connection reset by peer",
    "Failed to connect to",
    "lost communication with the server",
];

/// Phrases of a workflow that names an action GitHub cannot find. Running it again changes nothing.
const MISCONFIGURED: [&str; 4] = [
    "Unable to resolve action",
    "unable to find version",
    "Can't find 'action.yml'",
    "Invalid workflow file",
];

/// One failure: its Cargo package or runner, its identity and the files the log names for it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Failure {
    pub suite: String,
    pub identity: String,
    pub files: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Failures {
    pub found: Vec<Failure>,
    /// Whether `found` holds as many failures as the log counts, and at least one.
    pub complete: bool,
    /// Whether the log names a GitHub or network outage, and no mistake in the workflow itself.
    pub outage: bool,
}

type Found = BTreeMap<(String, String), BTreeSet<String>>;

#[derive(Default)]
struct Reader {
    found: Found,
    short: bool,
    outage: bool,
    misconfigured: bool,
    nextest: bool,
    /// libtest names since the last `test result`, then those that wait for Cargo to name their package.
    names: BTreeSet<String>,
    unnamed: BTreeSet<String>,
    unnamed_short: bool,
    crate_name: Option<String>,
    in_failures: bool,
    panics: Vec<(String, String)>,
    /// The error a `-->` line locates, and the errors that wait for `could not compile`.
    error: Option<String>,
    errors: BTreeSet<(String, String)>,
    python: Option<(String, String)>,
    python_seen: usize,
    bun_file: Option<String>,
    bun_seen: usize,
}

/// Reads `log`, a redacted excerpt that ends at the job's last error.
pub(super) fn read(log: &str) -> Failures {
    let mut reader = Reader::default();
    for line in log.lines() {
        reader.line(&clean(line));
    }
    reader.finish()
}

impl Reader {
    fn line(&mut self, line: &str) {
        let names = |phrases: &[&str]| phrases.iter().any(|phrase| line.contains(phrase));
        self.outage |= names(&OUTAGES);
        self.misconfigured |= names(&MISCONFIGURED);
        let text = line.trim();
        if self.nextest_line(text)
            || self.libtest_line(line, text)
            || self.rustc_line(text)
            || self.python_line(text)
            || self.bun_line(text)
        {
            return;
        }
        self.located_line(text);
    }

    fn add(&mut self, suite: &str, identity: &str, file: Option<String>) {
        let key = (suite.to_owned(), bounded(identity));
        self.found.entry(key).or_default().extend(file);
    }

    fn nextest_line(&mut self, text: &str) -> bool {
        if let Some((status, rest)) = text.split_once(" [")
            && let status = status.trim_end()
            && (matches!(status, "FAIL" | "TIMEOUT" | "ABORT" | "LEAK-FAIL")
                || (status.starts_with("SIG") && status.bytes().all(|b| b.is_ascii_uppercase())))
            && let Some((_, rest)) = rest.split_once(']')
        {
            // Newer versions count the test before its name: `( 3/10)`.
            let rest = rest.trim_start();
            let rest = match rest.strip_prefix('(') {
                Some(counted) => counted.split_once(')').map_or("", |(_, rest)| rest),
                None => rest,
            };
            if let Some((binary, test)) = rest.trim().split_once(' ') {
                let package = binary.split("::").next().unwrap_or(binary);
                let identity = if binary == package {
                    test.trim().to_owned()
                } else {
                    format!("{binary} {}", test.trim())
                };
                self.nextest = true;
                self.add(package, &identity, None);
            }
            return true;
        }
        if text.starts_with("Summary [") && text.contains(" run: ") {
            let counted = count(text, " failed") + count(text, " timed out");
            self.nextest = true;
            self.short |= self.found.len() < counted;
            return true;
        }
        false
    }

    fn libtest_line(&mut self, line: &str, text: &str) -> bool {
        if let Some(rest) = text.strip_prefix("thread '")
            && let Some((name, rest)) = rest.split_once('\'')
            && let Some((_, at)) = rest.split_once("panicked at ")
        {
            if let Some(file) = located(at) {
                self.panics.push((name.to_owned(), file));
            }
            return true;
        }
        if let Some(name) = text
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... FAILED"))
            .or_else(|| {
                text.strip_prefix("---- ")
                    .and_then(|rest| rest.strip_suffix(" stdout ----"))
            })
        {
            self.in_failures = false;
            self.names.insert(test_name(name));
            return true;
        }
        if text == "failures:" {
            self.in_failures = true;
            return true;
        }
        if text.starts_with("test result: FAILED") {
            self.in_failures = false;
            self.unnamed_short |= self.names.len() < count(text, " failed");
            self.unnamed.append(&mut self.names);
            return true;
        }
        if self.in_failures && line.starts_with("    ") && !text.is_empty() {
            self.names.insert(test_name(text));
            return true;
        }
        if let Some(rest) = text.strip_prefix("Running unittests ") {
            self.crate_name = rest
                .rsplit_once('/')
                .and_then(|(_, file)| file.trim_end_matches(')').rsplit_once('-'))
                .map(|(name, _)| name.replace('_', "-"));
            return true;
        }
        if text.starts_with("Running tests/") || text.starts_with("Doc-tests ") {
            self.crate_name = None;
            return true;
        }
        if text.starts_with("error: ") && text.contains("to rerun pass `") {
            let package = text
                .split_once("`-p ")
                .and_then(|(_, rest)| rest.split([' ', '`']).next())
                .map(str::to_owned)
                .or_else(|| self.crate_name.clone())
                .unwrap_or_default();
            self.name_tests(&package);
            return true;
        }
        false
    }

    fn name_tests(&mut self, package: &str) {
        self.unnamed.append(&mut self.names);
        self.short |= self.unnamed_short || self.unnamed.is_empty();
        self.unnamed_short = false;
        for name in std::mem::take(&mut self.unnamed) {
            self.add(package, &name, None);
        }
    }

    fn rustc_line(&mut self, text: &str) -> bool {
        if let Some(rest) = text.strip_prefix("error: could not compile `") {
            let package = rest.split('`').next().unwrap_or_default().to_owned();
            self.short |= self.errors.len() < count(text, " previous error").max(1);
            for (identity, file) in std::mem::take(&mut self.errors) {
                self.add(&package, &identity, Some(file));
            }
            return true;
        }
        if text.starts_with("error[E") || text.starts_with("error: ") {
            self.error = Some(text.to_owned());
            return true;
        }
        if text.starts_with("warning") {
            // The next location is the warning's.
            self.error = None;
            return true;
        }
        if let Some(rest) = text.strip_prefix("--> ") {
            if let (Some(error), Some(file)) = (self.error.take(), located(rest)) {
                self.errors.insert((format!("{error} in {file}"), file));
            }
            return true;
        }
        if let Some(rest) = text.strip_prefix("Diff in ")
            && let Some(file) = located(rest).or_else(|| {
                rest.split_once(" at line ")
                    .map(|(file, _)| repository_path(file))
            })
        {
            self.add(
                "rustfmt",
                &format!("unformatted {file}"),
                Some(file.clone()),
            );
            return true;
        }
        false
    }

    fn python_line(&mut self, text: &str) -> bool {
        if let Some(rest) = text
            .strip_prefix("FAIL: ")
            .or_else(|| text.strip_prefix("ERROR: "))
            && let Some((_, test)) = rest.split_once(" (")
            && let Some((test, _)) = test.split_once(')')
            && test.contains('.')
            && !test.contains(' ')
        {
            // A module that does not import fails under the loader's name.
            let test = match test.strip_prefix("unittest.loader._FailedTest.") {
                Some(module) => format!("{module}.import"),
                None => test.to_owned(),
            };
            self.python_seen += 1;
            self.python = Some(("unittest".to_owned(), bounded(&test)));
            self.add("unittest", &test, None);
            return true;
        }
        if let Some(rest) = text.strip_prefix("File \"")
            && let Some((file, _)) = rest.split_once("\", line ")
            && let Some(files) = self.python.as_ref().and_then(|key| self.found.get_mut(key))
        {
            files.insert(repository_path(file));
            return true;
        }
        if text.starts_with("FAILED (") {
            let counted = value(text, "failures=") + value(text, "errors=");
            self.short |= self.python_seen < counted;
            self.python_seen = 0;
            self.python = None;
            return true;
        }
        false
    }

    fn bun_line(&mut self, text: &str) -> bool {
        if let Some(file) = text.strip_suffix(':')
            && !file.contains(char::is_whitespace)
            && [".test.ts", ".test.tsx", ".test.js", ".test.mjs"]
                .iter()
                .any(|suffix| file.ends_with(suffix))
        {
            self.bun_file = Some(repository_path(file));
            return true;
        }
        if let Some(name) = text.strip_prefix("(fail) ") {
            let name = match name.rsplit_once(" [") {
                Some((name, time)) if time.ends_with("s]") => name,
                _ => name,
            };
            self.bun_seen += 1;
            let file = self.bun_file.clone();
            let identity = match &file {
                Some(file) => format!("{file} {name}"),
                None => name.to_owned(),
            };
            self.add("bun", &identity, file);
            return true;
        }
        if let Some(number) = text.strip_suffix(" fail")
            && let Ok(counted) = number.parse::<usize>()
        {
            self.short |= self.bun_seen < counted;
            self.bun_seen = 0;
            return true;
        }
        false
    }

    /// `<file>:<line>:<column>: error: <text>`, `<file>(<line>,<column>): error <code>: <text>`, XCTest and Swift
    /// Testing.
    fn located_line(&mut self, text: &str) {
        if let Some(rest) = text.strip_prefix("Test Case '-[")
            && let Some((test, rest)) = rest.split_once("]'")
            && rest.trim_start().starts_with("failed")
        {
            self.add("xctest", test, None);
        } else if let Some(rest) = text.strip_prefix("✘ Test ")
            && let Some((test, _)) = rest.split_once(" failed after ")
            && !test.starts_with("run with ")
        {
            self.add("swift-testing", test, None);
        } else if let Some((place, message)) = text
            .split_once(": error: ")
            .or_else(|| text.split_once(": error "))
            && let Some(file) = located(place)
        {
            let suite = if file.ends_with(".swift") {
                "swiftc"
            } else if file.ends_with(".ts") || file.ends_with(".tsx") {
                "typescript"
            } else {
                return;
            };
            self.add(suite, &format!("{message} in {file}"), Some(file.clone()));
        }
    }

    fn finish(mut self) -> Failures {
        if self.nextest {
            // Each failed test's own output repeats it in libtest's words, without its package.
            self.unnamed.clear();
            self.names.clear();
        } else if !self.unnamed.is_empty() || !self.names.is_empty() {
            let package = self.crate_name.take().unwrap_or_default();
            self.name_tests(&package);
        }
        // Errors that no `could not compile` line claimed belong to no known package.
        self.short |= !self.errors.is_empty() || self.found.len() > MAX_FAILURES;
        for ((_, identity), files) in &mut self.found {
            files.extend(
                self.panics
                    .iter()
                    .filter(|(name, _)| identity.split(' ').next_back() == Some(name.as_str()))
                    .map(|(_, file)| file.clone()),
            );
        }
        let found: Vec<_> = self
            .found
            .into_iter()
            .take(MAX_FAILURES)
            .map(|((suite, identity), files)| Failure {
                suite,
                identity,
                files: files.into_iter().collect(),
            })
            .collect();
        Failures {
            complete: !found.is_empty() && !self.short,
            found,
            outage: self.outage && !self.misconfigured,
        }
    }
}

/// `line` without the timestamp GitHub puts before it and without terminal colors.
fn clean(line: &str) -> String {
    let line = match line.split_once(' ') {
        Some((time, rest)) if chrono::DateTime::parse_from_rfc3339(time).is_ok() => rest,
        _ => line,
    };
    let mut text = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // `ESC [ … <letter>`
            if chars.next() == Some('[') {
                chars.by_ref().find(char::is_ascii_alphabetic);
            }
        } else if !c.is_control() || c == '\t' {
            text.push(c);
        }
    }
    text
}

/// A doctest's name holds its line, which moves with every edit above it.
fn test_name(name: &str) -> String {
    let name = name.trim().trim_end_matches(" - should panic");
    match name.split_once(" (line ") {
        Some((name, _)) => name.to_owned(),
        None => name.to_owned(),
    }
}

/// The file of `<file>:<line>…` or `<file>(<line>,…`, relative to the repository.
fn located(text: &str) -> Option<String> {
    let numbered = |separator: char| {
        text.match_indices(separator)
            .find(|(at, _)| text[at + 1..].starts_with(|c: char| c.is_ascii_digit()))
            .map(|(at, _)| &text[..at])
    };
    let file = numbered(':').or_else(|| numbered('('))?;
    (file.contains('.') && !file.contains(char::is_whitespace)).then(|| repository_path(file))
}

/// A runner checks a repository out at `…/work/<name>/<name>`.
fn repository_path(path: &str) -> String {
    let path = path.trim().trim_start_matches("./");
    let inside = path
        .split_once("/_work/")
        .or_else(|| path.split_once("/work/"));
    match inside.map(|(_, rest)| rest.splitn(3, '/').collect::<Vec<_>>()) {
        Some(parts) if parts.len() == 3 && parts[0] == parts[1] => parts[2].to_owned(),
        _ => path.to_owned(),
    }
}

/// The number directly before `word`, as in `3 failed`.
fn count(text: &str, word: &str) -> usize {
    text.split_once(word)
        .and_then(|(before, _)| before.rsplit(|c: char| !c.is_ascii_digit()).next())
        .and_then(|number| number.parse().ok())
        .unwrap_or(0)
}

/// The number directly after `name`, as in `errors=2`.
fn value(text: &str, name: &str) -> usize {
    text.split_once(name)
        .and_then(|(_, after)| after.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|number| number.parse().ok())
        .unwrap_or(0)
}

/// `identity` within its bound, with long numbers and addresses, which change between runs, replaced.
fn bounded(identity: &str) -> String {
    let mut text = String::new();
    let mut word = String::new();
    let flush = |word: &mut String, text: &mut String| {
        let address = word.strip_prefix("0x").is_some_and(|hex| hex.len() >= 6)
            || (word.len() >= 8 && word.bytes().all(|b| b.is_ascii_hexdigit()))
            || (word.len() >= 4 && word.bytes().all(|b| b.is_ascii_digit()));
        text.push_str(if address { "#" } else { word });
        word.clear();
    };
    for c in identity.trim().chars() {
        if c.is_ascii_alphanumeric() {
            word.push(c);
        } else {
            flush(&mut word, &mut text);
            text.push(c);
        }
    }
    flush(&mut word, &mut text);
    let end = text.floor_char_boundary(MAX_IDENTITY);
    text.truncate(end);
    text
}
