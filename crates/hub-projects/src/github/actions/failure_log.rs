//! The failures a job's redacted log excerpt names, each as a stable suite and identity. It reads the formats this
//! repository's checks print: nextest, libtest, Conn for Mac's parallel test runner
//! (`conn/apps/gpui/scripts/run-tests-parallel.py`), rustc, clippy, rustfmt, Python's unittest, Swift, TypeScript and Bun.
//! For Laravel and Vite repositories it also reads Pest, PHPUnit, Vitest and the errors Vite stops on at startup.
//! Anything else leaves the job incomplete, so nobody takes a bare exit code for an identity.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest as _, Sha256};

/// Bump when the parser, signature normalization or persisted job projection changes.
pub(super) const VERSION: i64 = 1;

/// The most failures kept of one job.
const MAX_FAILURES: usize = 64;
/// The longest identity kept.
const MAX_IDENTITY: usize = 240;
/// How the error starts that `laravel-vite-plugin` throws when a job starts Vite's dev server.
const HMR_IN_CI: &str = "Error: You should not run the Vite HMR server";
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
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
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

/// The suite and identity a failure is kept under.
type Key = (String, String);
type Found = BTreeMap<Key, BTreeSet<String>>;

#[derive(Default)]
struct Reader {
    found: Found,
    short: bool,
    outage: bool,
    misconfigured: bool,
    /// The tests nextest names as failed, before and after its summary, and how many the summaries count.
    nextest: BTreeSet<(String, String)>,
    nextest_counted: Option<usize>,
    /// libtest names since the last `test result`, then those that wait for Cargo to name their package.
    names: BTreeSet<String>,
    unnamed: BTreeSet<String>,
    unnamed_short: bool,
    crate_name: Option<String>,
    in_failures: bool,
    /// Names from before a gap in the excerpt, which may belong to another target than those after it.
    before_gap: BTreeSet<String>,
    runner: Runner,
    panics: Vec<(String, String)>,
    /// The error a `-->` line locates, and the errors that wait for `could not compile`.
    error: Option<String>,
    errors: BTreeSet<(String, String)>,
    python: Option<(String, String)>,
    python_seen: usize,
    bun_file: Option<String>,
    bun_seen: usize,
    pest: Pest,
    /// The failures PHPUnit named since its last summary, as kept.
    phpunit: BTreeSet<Key>,
    /// The PHP failure described now.
    php: Option<Key>,
    /// The number of the last entry in PHPUnit's list of errors or failures, while such a list is read.
    phpunit_list: Option<usize>,
    vitest: Vitest,
    vite: Vite,
}

/// What Pest says before its summary: a list of every test under its class, then a heading for each failure.
#[derive(Default)]
struct Pest {
    /// The failures whose headings show their whole name, as kept.
    named: BTreeSet<Key>,
    /// The headings cut to the terminal's width: the key each is kept under so far, its class and the rest of its title.
    cut: Vec<(Key, String, String)>,
    /// The class the list describes now, and the failed tests it shows whole. The list has more room than a heading.
    class: Option<String>,
    listed: BTreeSet<(String, String)>,
}

/// One run of Vitest: its failures between dividers numbered from one, then its summary.
#[derive(Default)]
struct Vitest {
    /// The failed tests and suites, as kept, and the files of both with their project.
    tests: BTreeSet<Key>,
    suites: BTreeSet<Key>,
    files: BTreeSet<String>,
    /// Whether it lists failed suites now, which its summary does not count as tests, and how many it announced.
    in_suites: bool,
    suites_counted: Option<usize>,
    /// The failures that share the error described now.
    current: Vec<Key>,
    divider: usize,
    /// The excerpt left out a part of the failures.
    cut: bool,
    summary: Option<VitestSummary>,
}

/// The end of a run. A row that is missing or cut short counts nothing, which is not the same as no failure.
#[derive(Default)]
struct VitestSummary {
    files: Option<usize>,
    tests: Option<usize>,
    /// Errors outside every test, or leaks, which nothing here names.
    others: bool,
    /// Whether `Start at` followed, the row after every one that can report a failure.
    whole: bool,
}

/// An error that kept Vite or Vitest from starting.
#[derive(Default)]
struct Vite {
    /// The suite whose heading announced an error that no line named yet.
    announced: Option<&'static str>,
    /// The configuration that did not load.
    config: Option<String>,
    /// The error whose stack is read now.
    current: Option<Key>,
}

/// Where [`super::excerpt_with_diagnostic_head`] left lines out.
const GAP: &str = "... [backtrace omitted] ...";
/// The runner's recap (`RECAP_BYTES`, `TIMESTAMP_BYTES`). Past half of it, a target's tests may have been left out
/// without a word.
const RECAP_BYTES: usize = 3000;
const TIMESTAMP_BYTES: usize = 29;

/// What the parallel runner says about its failed targets: the whole output of each, then a bounded recap.
#[derive(Default)]
struct Runner {
    targets: BTreeMap<String, Target>,
    /// How many failed targets the recap counts.
    counted: Option<usize>,
    /// The failures the output read now counts in its own `test result` lines.
    results: Option<usize>,
    /// Whether Cargo named the package of the doctests read now.
    named: bool,
    recap: bool,
    recap_bytes: usize,
    /// The target the recap describes, and whether its last line named a test.
    current: Option<String>,
    headed: bool,
}

/// One failed target.
#[derive(Default)]
struct Target {
    tests: BTreeSet<String>,
    counted: Option<usize>,
    /// The recap listed every test it did not show.
    listed: bool,
    /// The recap says that it left tests out, or cut a name.
    cut: bool,
    /// Where a target without named tests panicked.
    crash: Option<String>,
    /// Its doctests were already added with the package Cargo named.
    added: bool,
}

/// Whether a panicking thread's name is the runtime's, not a test's.
fn runtime_thread(name: &str) -> bool {
    name == "main" || name == "<unnamed>" || name.starts_with("tokio-")
}

/// Reads `log`, a redacted excerpt that ends at the job's last error.
pub(super) fn read(log: &str) -> Failures {
    // Colors can split a credential, so it is whole for the redactor only without them.
    let cleaned = log.lines().map(clean).collect::<Vec<_>>().join("\n");
    let mut reader = Reader::default();
    for line in orbit_redact::redact_credentials(&cleaned).lines() {
        reader.line(line);
    }
    reader.finish()
}

impl Reader {
    fn line(&mut self, line: &str) {
        let names = |phrases: &[&str]| phrases.iter().any(|phrase| line.contains(phrase));
        self.outage |= names(&OUTAGES);
        self.misconfigured |= names(&MISCONFIGURED);
        let text = line.trim();
        if text == GAP {
            self.before_gap.append(&mut self.names);
            self.before_gap.append(&mut self.unnamed);
            self.runner.results = None;
            self.runner.named = false;
            self.php = None;
            self.phpunit_list = None;
            self.pest.class = None;
            self.vitest.cut |= !self.vitest.files.is_empty();
            self.vitest.current.clear();
            self.short |= self.vite.announced.is_some();
            self.vite = Vite::default();
            return;
        }
        if self.runner_line(line, text) {
            return;
        }
        if self.nextest_line(text)
            || self.libtest_line(line, text)
            || self.rustc_line(text)
            || self.python_line(text)
            || self.bun_line(text)
            || self.pest_line(text)
            || self.phpunit_line(text)
            || self.php_location(text)
            || self.vitest_line(text)
            || self.vite_line(text)
        {
            return;
        }
        self.located_line(text);
    }

    fn add(&mut self, suite: &str, identity: &str, file: Option<String>) -> Key {
        self.keep((suite.to_owned(), bounded(identity)), file)
    }

    /// Adds a test under the name its source gives it, numbers included: `accepts 2024` is not `accepts 2025`.
    fn add_test(&mut self, suite: &str, name: &str, file: Option<String>) -> Key {
        self.keep((suite.to_owned(), exact(name)), file)
    }

    fn keep(&mut self, key: Key, file: Option<String>) -> Key {
        self.found.entry(key.clone()).or_default().extend(file);
        key
    }

    fn runner_line(&mut self, line: &str, text: &str) -> bool {
        let framed = |start: &str| text.strip_prefix(start)?.strip_suffix(" ---");
        if framed("--- output: ").is_some() {
            self.start_target();
            return true;
        }
        if let Some(label) = framed("--- end: ") {
            let mut tests = std::mem::take(&mut self.names);
            tests.append(&mut self.unnamed);
            let (results, named) = (self.runner.results, self.runner.named);
            let target = self.runner.targets.entry(label.to_owned()).or_default();
            target.tests.append(&mut tests);
            target.counted = target.counted.max(results);
            target.added |= named;
            self.start_target();
            return true;
        }
        // `[FAILED (exit 101)   1.2s] <label> — test result: FAILED. 39 passed; 1 failed; …`
        if text.starts_with("[FAILED (exit ")
            && let Some((_, rest)) = text.split_once("s] ")
        {
            let (label, result) = rest.split_once(" — ").unwrap_or((rest, ""));
            let target = self.runner.targets.entry(label.to_owned()).or_default();
            if result.contains(" failed") {
                target.counted = target.counted.max(Some(count(result, " failed")));
            }
            return true;
        }
        if text == "==> failure recap (full output above)" {
            self.start_target();
            self.runner.recap = true;
            return true;
        }
        if !self.runner.recap {
            return false;
        }
        self.runner.recap_bytes += line.len() + 1 + TIMESTAMP_BYTES;
        if text.starts_with("==> ") && text.contains(" test target(s) failed") {
            self.runner.counted = Some(count(text, " test target(s) failed"));
            self.runner.recap = false;
        } else if let Some((label, _)) = text
            .strip_prefix("FAILED ")
            .and_then(|rest| rest.rsplit_once(" (exit "))
        {
            self.runner.targets.entry(label.to_owned()).or_default();
            self.runner.current = Some(label.to_owned());
            self.runner.headed = false;
        } else if let Some((_, labels)) = text
            .strip_prefix("also FAILED (")
            .and_then(|rest| rest.split_once("): "))
        {
            for label in without_more(labels).0.split(", ") {
                self.runner.targets.entry(label.to_owned()).or_default();
            }
        } else {
            self.recap_line(text);
        }
        true
    }

    /// A line under a target's label in the recap.
    fn recap_line(&mut self, text: &str) {
        let headed = std::mem::take(&mut self.runner.headed);
        let Some(target) = self
            .runner
            .current
            .as_ref()
            .and_then(|label| self.runner.targets.get_mut(label))
        else {
            return;
        };
        if text.starts_with("---- ") {
            match text
                .strip_prefix("---- ")
                .and_then(|rest| rest.strip_suffix(" stdout ----"))
            {
                Some(name) => _ = target.tests.insert(test_name(name)),
                None => target.cut = true,
            }
            self.runner.headed = true;
        } else if let Some((name, rest)) = text
            .strip_prefix("thread '")
            .and_then(|rest| rest.split_once('\''))
        {
            let file = rest
                .split_once("panicked at ")
                .and_then(|(_, at)| located(at));
            if runtime_thread(name) {
                target.crash = target.crash.take().or(file);
            } else if !headed {
                let name = test_name(name);
                self.panics.extend(file.map(|file| (name.clone(), file)));
                target.tests.insert(name);
            }
        } else if text.starts_with("thread '") {
            target.cut = true;
        } else if let Some(rest) = text.strip_prefix("not shown in full (") {
            match rest.split_once("): ").map(|(_, names)| without_more(names)) {
                Some((names, whole)) => {
                    target.tests.extend(names.split(", ").map(test_name));
                    target.listed = whole;
                    target.cut |= !whole;
                }
                None => target.cut = true,
            }
        }
    }

    fn start_target(&mut self) {
        self.names.clear();
        self.unnamed.clear();
        self.before_gap.clear();
        self.in_failures = false;
        self.unnamed_short = false;
        self.runner.results = None;
        self.runner.named = false;
    }

    /// Adds the runner's failed targets, each with its package. One whose tests are not all known leaves the job short.
    fn finish_runner(&mut self) {
        let runner = std::mem::take(&mut self.runner);
        self.start_target();
        self.short |= runner
            .counted
            .is_some_and(|counted| runner.targets.len() < counted);
        let roomy = runner.recap_bytes <= RECAP_BYTES / 2;
        for (label, target) in runner.targets {
            if target.added {
                continue;
            }
            // `<package> (lib)` or `<package> :: <target> (<kind>)`. The doctests of the workspace name no package.
            let Some((name, kind)) = label.rsplit_once(" (") else {
                self.short = true;
                continue;
            };
            let package = name.split(" :: ").next().unwrap_or(name);
            let library = name == package && kind == "lib)";
            let identity = |what: &str| {
                if library {
                    what.to_owned()
                } else {
                    format!("{label} {what}")
                }
            };
            for test in &target.tests {
                self.add(package, &identity(test), None);
            }
            let whole = match target.counted {
                Some(counted) => target.tests.len() >= counted,
                None => !target.cut && (target.listed || roomy),
            };
            if target.tests.is_empty()
                && target.counted.is_none()
                && let Some(file) = &target.crash
            {
                self.add(
                    package,
                    &identity(&format!("panic in {file}")),
                    Some(file.clone()),
                );
                self.short |= !whole;
            } else {
                self.short |= !whole || target.tests.is_empty();
            }
        }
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
                self.add(package, &identity, None);
                self.nextest
                    .insert((package.to_owned(), bounded(&identity)));
            }
            return true;
        }
        // `Summary [   1.0s] 5/9 tests run: 2 passed (1 slow), 2 failed, 1 timed out, 0 skipped`, then the failures again.
        if text.starts_with("Summary [")
            && let Some((_, results)) = text.split_once(" run: ")
        {
            let failed: usize = results
                .split(", ")
                .filter(|result| result.contains(" failed") || result.contains(" timed out"))
                .filter_map(|result| result.split(' ').next()?.parse::<usize>().ok())
                .sum();
            self.nextest_counted = Some(self.nextest_counted.unwrap_or(0) + failed);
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
                self.panics.push((test_name(name), file));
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
            let failed = count(text, " failed");
            self.unnamed_short |= self.names.len() < failed;
            self.runner.results = Some(self.runner.results.unwrap_or(0) + failed);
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
        self.unnamed.append(&mut self.before_gap);
        self.runner.named = true;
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

    /// `FAIL  <class>` over `⨯ <test>   <seconds>s` for each failed test, then `FAILED  <class> > <test>   <exception>`
    /// for each again, then `Tests:    1 failed, 2 passed (3 assertions)`. Laravel's `artisan test` prints PHPUnit's
    /// tests this way too.
    fn pest_line(&mut self, text: &str) -> bool {
        if let Some(rest) = text.strip_prefix("FAILED ")
            && let Some((class, title)) = rest.trim_start().split_once(" > ")
            && class_name(class)
        {
            // The exception stands apart, at the end of the line.
            let title = match title.rsplit_once("  ") {
                Some((title, exception)) if class_name(exception) => title,
                _ => title,
            };
            // Only the headings quote the groups of a test.
            let title = title.trim().replace('`', "");
            let key = self.add_test("pest", &format!("{class} > {title}"), None);
            self.php = Some(key.clone());
            match title.strip_suffix('…') {
                Some(shown) => self
                    .pest
                    .cut
                    .push((key, class.to_owned(), shown.to_owned())),
                // A name printed twice does not stand for another failure.
                None => self.short |= !self.pest.named.insert(key),
            }
            return true;
        }
        if let Some(rest) = text.strip_prefix("FAIL ")
            && let Some(class) = rest.trim().split(" - ").next()
            && class_name(class)
        {
            self.pest.class = Some(class.to_owned());
            return true;
        }
        if let Some(row) = text.strip_prefix("⨯ ")
            && let Some(class) = &self.pest.class
        {
            let title = match row.rsplit_once("  ") {
                Some((title, time)) if seconds(time) => title,
                _ => row,
            };
            // A cut name is followed by its time without the gap.
            let cut = title.ends_with('…')
                || title
                    .rsplit_once("… ")
                    .is_some_and(|(_, time)| seconds(time));
            if !cut {
                let title = title.trim().replace('`', "");
                self.pest.listed.insert((class.clone(), title));
            }
            return true;
        }
        if let Some(rest) = text.strip_prefix("Tests:")
            && !text.contains(", Assertions: ")
        {
            let rest = rest.trim();
            match pest_failed(rest) {
                Some(failed) => self.finish_pest(failed),
                // Other runners start their totals with the same word.
                None => {
                    self.short |= rest.starts_with(|c: char| c.is_ascii_digit())
                        && (!rest.ends_with(" total") || rest.contains(" failed"));
                }
            }
            self.php = None;
            return true;
        }
        false
    }

    /// Compares what Pest named with the `failed` tests its summary counts. A heading that was cut names a test only
    /// when the list shows the one failed test it can be: several tests of a class may start with the same words.
    fn finish_pest(&mut self, failed: usize) {
        let Pest {
            mut named,
            cut,
            listed,
            ..
        } = std::mem::take(&mut self.pest);
        let whole = named.clone();
        for (key, class, shown) in cut {
            let mut tests = listed
                .iter()
                .filter(|(of, title)| *of == class && title.starts_with(shown.as_str()))
                .map(|(_, title)| ("pest".to_owned(), exact(&format!("{class} > {title}"))))
                .filter(|test| !whole.contains(test));
            let (Some(test), None) = (tests.next(), tests.next()) else {
                self.short = true;
                continue;
            };
            let files = self.found.remove(&key).unwrap_or_default();
            self.found.entry(test.clone()).or_default().extend(files);
            // Two headings of one listed test: at least one of them is another's.
            self.short |= !named.insert(test);
        }
        self.short |= named.len() != failed;
    }

    /// `There was 1 failure:`, `1) <class>::<test>` for each, then `Tests: 3, Assertions: 3, Failures: 1.`. Lists of
    /// risky tests and warnings look the same.
    fn phpunit_line(&mut self, text: &str) -> bool {
        if (text.starts_with("There was ") || text.starts_with("There were "))
            && text.ends_with(':')
        {
            let failed = [" error:", " errors:", " failure:", " failures:"]
                .iter()
                .any(|kind| text.ends_with(kind));
            self.phpunit_list = failed.then_some(0);
            self.php = None;
            return true;
        }
        if let Some(last) = self.phpunit_list
            && let Some((number, test)) = text.split_once(") ")
            && number.parse() == Ok(last + 1)
            && let test = without_data(test)
            && let Some((class, method)) = test.split_once("::")
            && class_name(class)
            && !method.is_empty()
        {
            self.phpunit_list = Some(last + 1);
            let key = self.add_test("phpunit", test, None);
            self.short |= !self.phpunit.insert(key.clone());
            self.php = Some(key);
            return true;
        }
        if text.starts_with("Tests: ") && text.contains(", Assertions: ") {
            self.short |= phpunit_failed(text) != Some(self.phpunit.len());
            self.phpunit.clear();
            self.phpunit_list = None;
            self.php = None;
            return true;
        }
        false
    }

    /// The files of the PHP failure read now: `at <file>:<line>`, `<n>   <file>:<line>` or `<file>:<line>`.
    fn php_location(&mut self, text: &str) -> bool {
        let Some(files) = self.php.as_ref().and_then(|key| self.found.get_mut(key)) else {
            return false;
        };
        let place = text
            .strip_prefix("at ")
            .unwrap_or_else(|| text.trim_start_matches(|c: char| c.is_ascii_digit()))
            .trim_start();
        let Some(file) = located(place).filter(|file| file.ends_with(".php")) else {
            return false;
        };
        if !file.starts_with("vendor/") && !file.contains("/vendor/") {
            files.insert(file);
        }
        true
    }

    fn vitest_line(&mut self, text: &str) -> bool {
        if text.starts_with("RUN  v") {
            self.finish_vitest();
            return true;
        }
        if text.starts_with('⎯') {
            let words = text.trim_matches(['⎯', ' ']);
            if let Some((number, _)) = words
                .strip_prefix('[')
                .and_then(|rest| rest.split_once('/'))
            {
                self.vitest.divider += 1;
                self.vitest.cut |=
                    number.parse() != Ok(self.vitest.divider) || self.vitest.current.is_empty();
                self.vitest.current.clear();
                return true;
            }
            let suites = words.strip_prefix("Failed Suites ");
            self.vitest.in_suites = suites.is_some();
            if let Some(counted) = suites {
                self.vitest.suites_counted = counted.parse().ok();
                self.vitest.cut |= self.vitest.suites_counted.is_none();
            }
            return self.vitest.in_suites || words.starts_with("Failed Tests ");
        }
        if let Some(rest) = text.strip_prefix("FAIL ")
            && let Some((file, test)) = vitest_failure(rest)
        {
            let (label, path) = file;
            let place = format!("{label}{path}");
            let identity = match test {
                Some(test) => format!("{place} > {test}"),
                None => place.clone(),
            };
            let key = self.add_test("vitest", &identity, Some(repository_path(path)));
            self.vitest.files.insert(place);
            if test.is_none() || self.vitest.in_suites {
                self.vitest.suites.insert(key.clone());
            } else {
                self.vitest.tests.insert(key.clone());
            }
            self.vitest.current.push(key);
            return true;
        }
        if let Some(row) = text.strip_prefix("Test Files ") {
            self.vitest.current.clear();
            self.vitest.summary = Some(VitestSummary {
                files: vitest_failed(row),
                ..VitestSummary::default()
            });
            return true;
        }
        if let Some(summary) = &mut self.vitest.summary {
            if let Some(row) = text.strip_prefix("Tests ") {
                summary.tests = vitest_failed(row);
                return true;
            }
            if text.starts_with("Errors ") || text.starts_with("Leaks ") {
                summary.others = true;
                return true;
            }
            if text.starts_with("Start at ") {
                summary.whole = true;
                return true;
            }
        }
        // `❯ <function> <file>:<line>:<column>`
        if !self.vitest.current.is_empty()
            && let Some(frame) = text.strip_prefix("❯ ")
        {
            if let Some(file) = frame.rsplit(' ').next().and_then(source_file) {
                for key in &self.vitest.current {
                    self.found
                        .entry(key.clone())
                        .or_default()
                        .insert(file.clone());
                }
            }
            return true;
        }
        false
    }

    /// Compares what a run of Vitest named with what its summary counts.
    fn finish_vitest(&mut self) {
        let run = std::mem::take(&mut self.vitest);
        self.short |= match run.summary {
            Some(summary) => {
                run.cut
                    || !summary.whole
                    || summary.others
                    || summary.files != Some(run.files.len())
                    || summary.tests != Some(run.tests.len())
                    || run
                        .suites_counted
                        .is_some_and(|counted| run.suites.len() != counted)
                    || !run.suites.is_disjoint(&run.tests)
            }
            None => !run.files.is_empty(),
        };
    }

    /// Vitest's `Startup Error`, or Vite's own words for an error before it serves or builds anything. It is the only
    /// failure of its run, so nothing counts it.
    fn vite_line(&mut self, text: &str) -> bool {
        // Inside a test's failure the same words are that test's.
        if self.php.is_some() || !self.vitest.current.is_empty() {
            return false;
        }
        if let Some(path) = text.strip_prefix("failed to load config from ") {
            self.vite.config = Some(repository_path(path));
            return true;
        }
        let announced = match text {
            "error when starting dev server:" | "error during build:" => Some("vite"),
            _ if text.starts_with('⎯') && text.trim_matches(['⎯', ' ']) == "Startup Error" => {
                Some("vitest")
            }
            _ => None,
        };
        if announced.is_some() {
            self.short |= self.vite.announced.is_some();
            self.vite.announced = announced;
            self.vite.current = None;
            return true;
        }
        if text.is_empty() {
            self.vite.current = None;
            return false;
        }
        if text.starts_with("Plugin: ") && self.vite.announced.is_some() {
            return true;
        }
        let suite = self
            .vite
            .announced
            .take()
            .or_else(|| text.starts_with(HMR_IN_CI).then_some("vite"));
        if let Some(suite) = suite {
            if thrown(text) {
                let config = self.vite.config.take();
                self.vite.current = Some(self.add(suite, text, config));
            } else {
                self.short = true;
            }
            return true;
        }
        // `at <function> (<file>:<line>:<column>)`
        if let Some(files) = self
            .vite
            .current
            .as_ref()
            .and_then(|key| self.found.get_mut(key))
            && let Some(frame) = text.strip_prefix("at ")
        {
            let place = frame.rsplit([' ', '(']).next().unwrap_or(frame);
            files.extend(source_file(place));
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
        if !self.runner.targets.is_empty() {
            self.finish_runner();
        } else if !self.nextest.is_empty() || self.nextest_counted.is_some() {
            // Every run ends with its summary, so failures without one are not known to be all of them.
            self.short |= self
                .nextest_counted
                .is_none_or(|counted| self.nextest.len() < counted);
            // Each failed test's own output repeats it in libtest's words, without its package.
            self.unnamed.clear();
            self.names.clear();
        } else if !self.unnamed.is_empty() || !self.names.is_empty() || !self.before_gap.is_empty()
        {
            let package = self.crate_name.take().unwrap_or_default();
            self.name_tests(&package);
        }
        self.finish_vitest();
        // Failures that no summary counted, and a startup error that no line named.
        self.short |= !self.pest.named.is_empty()
            || !self.pest.cut.is_empty()
            || !self.phpunit.is_empty()
            || self.vite.announced.is_some();
        // Errors that no `could not compile` line claimed belong to no known package.
        self.short |= !self.errors.is_empty() || self.found.len() > MAX_FAILURES;
        for ((_, identity), files) in &mut self.found {
            files.extend(
                self.panics
                    .iter()
                    .filter(|(name, _)| {
                        // The identity may start with the test's target.
                        identity
                            .strip_suffix(bounded(name).as_str())
                            .is_some_and(|target| target.is_empty() || target.ends_with(' '))
                    })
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

/// `names` without the runner's ` and <n> more`, and whether nothing was left out.
fn without_more(names: &str) -> (&str, bool) {
    match names.rsplit_once(" and ") {
        Some((shown, rest))
            if rest
                .strip_suffix(" more")
                .is_some_and(|left| left.bytes().all(|b| b.is_ascii_digit())) =>
        {
            (shown, false)
        }
        _ => (names, true),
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

/// Whether `name` is a PHP class, with or without its namespace.
fn class_name(name: &str) -> bool {
    let name = name.trim();
    name.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '\\')
}

/// PHPUnit's name of a test without the values of its data set, which are no part of the name and can hold anything:
/// `test_a@admin with data ('x')`, or in older versions `test_a with data set "admin" ('x')`.
fn without_data(test: &str) -> &str {
    if let Some((name, _)) = test.split_once(" with data (") {
        return name;
    }
    let Some(set) = test.find(" with data set ") else {
        return test;
    };
    let named = if test[set..].starts_with(" with data set \"") {
        test[set..].find("\" (").map(|end| end + 1)
    } else {
        test[set..].find(" (")
    };
    named.map_or(test, |end| &test[..set + end])
}

/// The project label and file, and the test, of `[|<project>| ]<file> > <test>` or `<file> [ <file> ]`.
fn vitest_failure(text: &str) -> Option<((&str, &str), Option<&str>)> {
    const SCRIPTS: [&str; 8] = [".ts", ".tsx", ".js", ".jsx", ".mts", ".mjs", ".cts", ".cjs"];
    let text = text.trim();
    let (place, rest) = match text.split_once(" > ") {
        Some((place, test)) => (place, Some(without_attempt(test))),
        None => (
            text.split_once(" [ ").map_or(text, |(place, _)| place),
            None,
        ),
    };
    let start = place.rfind(' ').map_or(0, |space| space + 1);
    let (label, file) = place.split_at(start);
    SCRIPTS
        .iter()
        .any(|suffix| file.ends_with(suffix))
        .then_some(((label, file), rest))
}

/// Vitest's name of a test without the attempts it adds to one that ran more than once: `(initial run)`,
/// `(1st retry, 2nd retry)`, `(1st retry of 2nd repeat)` or `(2 times in 1st retry)`. Other words in parentheses are
/// the test's own, and so is `(2 times)` alone, which nothing tells apart from a title.
fn without_attempt(test: &str) -> &str {
    let nth = |text: &str, word: &str| {
        text.strip_suffix(word)
            .and_then(|rest| rest.strip_suffix(' '))
            .is_some_and(ordinal)
    };
    let attempt = |text: &str| {
        text == "initial run"
            || nth(text, "retry")
            || nth(text, "repeat")
            || text
                .split_once(" of ")
                .is_some_and(|(retry, repeat)| nth(retry, "retry") && nth(repeat, "repeat"))
    };
    let attempts = |text: &str| {
        text.split(", ")
            .all(|part| match part.split_once(" times in ") {
                Some((times, label)) => number(times).is_some_and(|n| n > 1) && attempt(label),
                None => attempt(part),
            })
    };
    match test
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
    {
        Some((name, label)) if attempts(label) => name,
        _ => test,
    }
}

/// Whether `text` is `1st`, `2nd`, `3rd`, `4th`, `11th` and so on.
fn ordinal(text: &str) -> bool {
    let end = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (digits, suffix) = text.split_at(end);
    number(digits).is_some_and(|n| {
        n > 0
            && suffix
                == match (n % 10, n % 100) {
                    (_, 11..=13) => "th",
                    (1, _) => "st",
                    (2, _) => "nd",
                    (3, _) => "rd",
                    _ => "th",
                }
    })
}

/// The number `text` is, written as a runner writes it.
fn number(text: &str) -> Option<usize> {
    let written =
        text.bytes().all(|b| b.is_ascii_digit()) && (text == "0" || !text.starts_with('0'));
    written.then(|| text.parse().ok()).flatten()
}

/// Whether `text` is a duration as Pest prints it, `0.02s`.
fn seconds(text: &str) -> bool {
    text.trim()
        .strip_suffix('s')
        .and_then(|time| time.split_once('.'))
        .is_some_and(|(whole, part)| {
            [whole, part].iter().all(|digits| {
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit() || b == b',')
            })
        })
}

/// The failures in `<n> <state>` parts, none when no part counts them. `None` when a part is not whole.
fn failed_part(parts: &str, separator: &str) -> Option<usize> {
    let mut failed = 0;
    for part in parts.split(separator) {
        let (counted, state) = part.trim().split_once(' ')?;
        let counted = number(counted)?;
        if state == "failed" {
            failed = counted;
        }
    }
    Some(failed)
}

/// The failures Pest counts in `1 failed, 2 passed (3 assertions)`. The assertions end the line, so without them it was
/// cut and its counts may be too.
fn pest_failed(text: &str) -> Option<usize> {
    let (parts, end) = text.split_once(" (")?;
    number(end.strip_suffix(')')?.split_once(" assertion")?.0)?;
    failed_part(parts, ", ")
}

/// The errors and failures PHPUnit counts in `Tests: 3, Assertions: 3, Failures: 1.`, which leaves out what is zero. A
/// full stop ends the line, so without it the line was cut.
fn phpunit_failed(text: &str) -> Option<usize> {
    let mut failed = 0;
    for part in text.strip_suffix('.')?.split(", ") {
        let (name, counted) = part.split_once(": ")?;
        let counted = number(counted)?;
        if name == "Errors" || name == "Failures" {
            failed += counted;
        }
    }
    Some(failed)
}

/// The failures Vitest counts in `2 failed | 1 passed (3)` or `no tests`. The total ends the row, so without it the row
/// was cut.
fn vitest_failed(row: &str) -> Option<usize> {
    let row = row.trim();
    if row == "no tests" {
        return Some(0);
    }
    let (parts, total) = row.rsplit_once(" (")?;
    number(total.strip_suffix(')')?)?;
    failed_part(parts, " | ")
}

/// Whether `text` is a thrown error with its message, as in `TypeError: x is not a function`. A bundler's
/// `Error: Build failed with 2 errors:` only announces others.
fn thrown(text: &str) -> bool {
    text.split_once(": ").is_some_and(|(kind, message)| {
        let name = kind.split(" [").next().unwrap_or(kind);
        name.ends_with("Error")
            && name.bytes().all(|b| b.is_ascii_alphanumeric())
            && !message.trim().is_empty()
            && !message.starts_with("Build failed with ")
    })
}

/// The repository's file at `place` in a JavaScript stack. Vite runs its configuration from a bundled copy,
/// `node_modules/.vite-temp/vite.config.ts.timestamp-<time>-<random>.mjs`.
fn source_file(place: &str) -> Option<String> {
    const BUNDLED: &str = "node_modules/.vite-temp/";
    let file = located(place.strip_prefix("file://").unwrap_or(place))?;
    if let Some((root, name)) = file.split_once(BUNDLED) {
        return Some(format!("{root}{}", name.split(".timestamp-").next()?));
    }
    (!file.contains("node_modules/")).then_some(file)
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

/// `name` within the bound of an identity. One that is longer ends in a hash of all of it, so names that differ only
/// past the bound stay apart.
fn exact(name: &str) -> String {
    const HASH: usize = 16;
    let name = name.trim();
    if name.len() <= MAX_IDENTITY {
        return name.to_owned();
    }
    let hash = format!("{:x}", Sha256::digest(name.as_bytes()));
    let start = &name[..name.floor_char_boundary(MAX_IDENTITY - HASH - 1)];
    format!("{start}#{}", &hash[..HASH])
}
