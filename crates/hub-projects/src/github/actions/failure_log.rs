//! The failures a job's redacted log excerpt names, each as a stable suite and identity. It reads the formats this
//! repository's checks print: nextest, libtest, Conn for Mac's parallel test runner
//! (`conn/apps/gpui/scripts/run-tests-parallel.py`), rustc, clippy, rustfmt, Python's unittest, Swift, TypeScript and Bun.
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
    /// The external service whose failure is the error that ended it.
    pub outage: Option<String>,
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
    /// The failed test whose own output is read now, and per failed test the service that ended each output shown.
    section: Option<Section>,
    ended: BTreeMap<Shown, Vec<Option<String>>>,
    /// The error a `-->` line locates, and the errors that wait for `could not compile`.
    error: Option<String>,
    errors: BTreeSet<(String, String)>,
    python: Option<(String, String)>,
    python_seen: usize,
    bun_file: Option<String>,
    bun_seen: usize,
}

/// Whose output a section is.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Shown {
    /// Nextest runs each test in a process of its own and names its package and binary.
    Nextest { package: String, identity: String },
    /// libtest names only the test, which another target can have too.
    Libtest(String),
}

/// The output of one failed test.
struct Section {
    of: Shown,
    /// The test's name in its binary, which is also the name of its thread.
    test: String,
    lines: Vec<String>,
}

/// The most lines of a panic message that are read.
const PANIC_LINES: usize = 3;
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
        self.read_section(text);
        if text == GAP {
            self.before_gap.append(&mut self.names);
            self.before_gap.append(&mut self.unnamed);
            self.runner.results = None;
            self.runner.named = false;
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
        {
            return;
        }
        self.located_line(text);
    }

    /// Keeps each failed test's own output apart, so what ended one test says nothing about another, not even one of the
    /// same name in another binary.
    fn read_section(&mut self, text: &str) {
        let listed = self.nextest_counted.is_some();
        let next = if let Some((status, rest)) = nextest_status(text) {
            // The list after the summary repeats the failures without their output.
            nextest_test(rest)
                .filter(|_| status == "FAIL" && !listed)
                .map(|(package, identity, test)| Section {
                    of: Shown::Nextest {
                        package: package.to_owned(),
                        identity: bounded(&identity),
                    },
                    test: test.to_owned(),
                    lines: Vec::new(),
                })
        } else if text == GAP {
            // What is left out may be the error.
            self.section = None;
            return;
        } else if text.starts_with("Summary [") || text.starts_with("##[") {
            None
        } else if matches!(&self.section, Some(section) if matches!(section.of, Shown::Nextest { .. }))
        {
            if let Some(section) = &mut self.section {
                section.lines.push(text.to_owned());
            }
            return;
        } else if let Some(name) = text
            .strip_prefix("---- ")
            .and_then(|rest| rest.strip_suffix(" stdout ----"))
        {
            Some(Section {
                of: Shown::Libtest(bounded(&test_name(name))),
                test: test_name(name),
                lines: Vec::new(),
            })
        } else if text == "failures:"
            || text.starts_with("test result: ")
            || text.starts_with("--- ")
        {
            None
        } else {
            if let Some(section) = &mut self.section {
                section.lines.push(text.to_owned());
            }
            return;
        };
        self.end_section();
        self.section = next;
    }

    fn end_section(&mut self) {
        if let Some(Section { of, test, lines }) = self.section.take() {
            self.ended
                .entry(of)
                .or_default()
                .push(ended_by(&test, &lines));
        }
    }

    fn add(&mut self, suite: &str, identity: &str, file: Option<String>) {
        let key = (suite.to_owned(), bounded(identity));
        self.found.entry(key).or_default().extend(file);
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
            if let Some((package, identity, _)) = nextest_test(rest) {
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
        self.end_section();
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
        // Every output shown of a test must say so. A name that several found tests have names none of them.
        let every = |outputs: &Vec<Option<String>>| {
            let first = outputs.first()?.clone();
            outputs.iter().all(Option::is_some).then_some(first)?
        };
        let named = |identity: &str, name: &str| {
            identity
                .strip_suffix(name)
                .is_some_and(|target| target.is_empty() || target.ends_with(' '))
        };
        let outages: BTreeMap<(String, String), String> = self
            .ended
            .iter()
            .filter_map(|(of, outputs)| {
                let key = match of {
                    Shown::Nextest { package, identity } => (package.clone(), identity.clone()),
                    Shown::Libtest(name) => {
                        let mut found = self
                            .found
                            .keys()
                            .filter(|(_, identity)| named(identity, name));
                        let only = found.next()?.clone();
                        if found.next().is_some() {
                            return None;
                        }
                        only
                    }
                };
                Some((key, every(outputs)?))
            })
            .collect();
        let found: Vec<_> = self
            .found
            .into_iter()
            .take(MAX_FAILURES)
            .map(|(key, files)| {
                let outage = outages.get(&key).cloned();
                let (suite, identity) = key;
                Failure {
                    outage,
                    suite,
                    identity,
                    files: files.into_iter().collect(),
                }
            })
            .collect();
        Failures {
            complete: !found.is_empty() && !self.short,
            found,
            outage: self.outage && !self.misconfigured,
        }
    }
}

/// A line that nextest starts with a status and a time, such as `FAIL [   0.010s] probe tests::fetch`.
fn nextest_status(text: &str) -> Option<(&str, &str)> {
    let (status, rest) = text.split_once(" [")?;
    let status = status.trim_end();
    let (time, rest) = rest.split_once(']')?;
    let timed = time
        .trim()
        .trim_start_matches(['>', ' '])
        .strip_suffix('s')
        .is_some_and(|time| time.parse::<f64>().is_ok());
    (timed
        && !status.is_empty()
        && status
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b' ' | b'-')))
    .then_some((status, rest))
}

/// The package, identity and name of the test after a status.
fn nextest_test(rest: &str) -> Option<(&str, String, &str)> {
    // Newer versions count the test before its name: `( 3/10)`.
    let rest = rest.trim_start();
    let rest = match rest.strip_prefix('(') {
        Some(counted) => counted.split_once(')').map_or("", |(_, rest)| rest),
        None => rest,
    };
    let (binary, test) = rest.trim().split_once(' ')?;
    let package = binary.split("::").next().unwrap_or(binary);
    let test = test.trim();
    let identity = if binary == package {
        test.to_owned()
    } else {
        format!("{binary} {test}")
    };
    Some((package, identity, test))
}

/// The external service whose failure ended `test`, from its own `output`: the panic of its own thread or, without any
/// panic, the error it returned. Whatever else it printed, such as a warning about a request that a later one made good, is
/// not what ended it.
fn ended_by(test: &str, output: &[String]) -> Option<String> {
    let panic = |line: &String| {
        let (thread, rest) = line.strip_prefix("thread '")?.split_once('\'')?;
        rest.contains("panicked at ").then(|| test_name(thread))
    };
    let panicked: Vec<_> = output
        .iter()
        .enumerate()
        .filter_map(|(at, line)| Some((at, panic(line)?)))
        .collect();
    if !panicked.is_empty() {
        let (at, _) = panicked
            .iter()
            .rfind(|(_, thread)| *thread == test_name(test) && !runtime_thread(thread))?;
        let message = output[at + 1..]
            .iter()
            .take(PANIC_LINES)
            .take_while(|line| {
                !line.is_empty()
                    && !line.starts_with("note: ")
                    && !line.starts_with("stack backtrace")
            })
            .collect::<Vec<_>>();
        return reported(&message);
    }
    // libtest prints what the test returned last: `Error: ` with the value, and an error report's chain of causes.
    let at = output
        .iter()
        .rposition(|line| line.starts_with("Error: "))?;
    let mut error = vec![&output[at]];
    let mut rest = output[at + 1..].iter().peekable();
    while rest.next_if(|line| line.is_empty()).is_some() {}
    if rest.next_if(|line| *line == "Caused by:").is_some() {
        while let Some(cause) = rest.next_if(|line| !line.is_empty() && !libtest_words(test, line))
        {
            error.push(cause);
        }
    }
    if !rest.all(|line| libtest_words(test, line)) {
        return None;
    }
    reported(&error)
}

/// The service that the lines of one error report, unless the error is a comparison.
fn reported(error: &[&String]) -> Option<String> {
    if error.iter().any(|line| compares(line)) {
        return None;
    }
    error.iter().find_map(|line| service_failure(line))
}

/// What libtest and nextest themselves print around the output of `test`.
fn libtest_words(test: &str, line: &str) -> bool {
    line.is_empty()
        || line == test
        || line == "failures:"
        || line.starts_with("running ")
        || line.starts_with("test ")
        || line.starts_with("note: ")
        || line.ends_with("───")
        || (line.starts_with("--- STD") && line.ends_with(" ---"))
}

/// Whether an error compares a result with a wanted one. A status it names may be the wanted one, so the failure is
/// the comparison.
fn compares(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "assert", "expect", "should", "want", "left:", "right:", "got ",
    ]
    .iter()
    .any(|word| text.contains(word))
}

/// The external service whose failure the error in `text` reports, in the words of the HTTP clients and Git: a named
/// public host that answered this request with a server error or did not resolve. Any other mention of a host or a status
/// proves nothing.
fn service_failure(text: &str) -> Option<String> {
    if let Some((_, rest)) = text.split_once("Could not resolve host: ") {
        let host = rest.split([' ', ',', ';', '"', '\'', ')']).next()?;
        return public(host).map(|host| format!("{host} did not resolve"));
    }
    let (_, rest) = text
        .split_once("https://")
        .or_else(|| text.split_once("http://"))?;
    let host = rest
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-')))
        .next()?;
    let host = public(host)?;
    if text.contains("dns error") && text.contains("failed to lookup address") {
        return Some(format!("{host} did not resolve"));
    }
    let code = [
        "HTTP status server error (",
        "kind: Status(",
        "The requested URL returned error: ",
    ]
    .iter()
    .find_map(|said| text.split_once(said)?.1.get(..3))
    .filter(|code| code.starts_with('5') && code.bytes().all(|b| b.is_ascii_digit()))?;
    Some(format!("{host} answered {code}"))
}

/// `host` when it names a public host.
fn public(host: &str) -> Option<String> {
    const RESERVED: [&str; 7] = [
        "test",
        "example",
        "invalid",
        "localhost",
        "local",
        "internal",
        "lan",
    ];
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let (rest, last) = host.rsplit_once('.')?;
    let documentation = rest.rsplit('.').next() == Some("example");
    (!rest.is_empty()
        && host.len() <= 253
        && last.bytes().all(|b| b.is_ascii_alphabetic())
        && !RESERVED.contains(&last)
        && !documentation)
        .then_some(host)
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
