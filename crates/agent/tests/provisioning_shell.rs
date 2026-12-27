//! Guards node provisioning against new, unreviewed shell.
//!
//! Roles provision a node and its Instance guests through typed steps: `orbit-host`, `orbit-incus`, `orbit-agent-tools`
//! and files the agent writes itself. This test finds every shell left in that code and fails unless it is listed in
//! [`EXCEPTIONS`] with an owner, a reason and its tests. The list holds only genuine exceptions, and its target is
//! empty.
//!
//! In scope: every role and role helper (`executor/roles/**`), node setup (`executor/node_setup/**`), the shared
//! helpers roles use in place of scripts (`crates/host`, `crates/incus`, `crates/agent-tools`), the templates the agent
//! embeds (`crates/agent/assets/**`), any file under `node/`, and every file those Rust sources embed with
//! `include_str!` or `include_bytes!`. A shell that moves to a new file, an embedded fragment or a generated unit in
//! these places is still found. Out of scope: Instance lifecycle, deploy and release commands, processes, schedules,
//! the macOS Instance lifecycle, the nested development fleet, other dependencies, and all test code.
//!
//! What counts as a shell:
//! - a shell named as a program in Rust: a `"sh"`, `"bash"`, `"/bin/sh"` or `"dash"` literal, however the command is
//!   assembled afterwards, except as the login shell of `useradd --shell` or an environment variable's value;
//! - a shell command line inside a string or embedded file: `sh -c`, `bash -euc`, `flock -n x sh -eu -c '..'`;
//! - a unit command that starts a shell: `ExecStart=/bin/sh ..`, `ExecStopPost=+/bin/bash ..`;
//! - an embedded script: an included `.sh` file or one that starts with `#!`, and any file under `node/` but its
//!   README;
//! - building a role's generic `Step::Script`.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;

/// A genuine, reviewed shell in scope: the file, how many shells it holds, who owns them, why each stays, what tests it.
struct Exception {
    file: &'static str,
    shells: usize,
    owner: &'static str,
    reason: &'static str,
    tests: &'static str,
}

/// Genuine exceptions only. A shell that a conversion to typed steps will remove is never listed.
const EXCEPTIONS: &[Exception] = &[];

/// Folders whose Rust provisions a node, relative to the repository root.
const RUST_SCOPE: &[&str] = &[
    "crates/agent/src/executor/roles",
    "crates/agent/src/executor/node_setup",
    "crates/host/src",
    "crates/incus/src",
    "crates/agent-tools/src",
];

/// Provisioning call sites inside files that are otherwise out of scope: the file and the functions to read.
/// Role converge starts the Schedule run reporter in each running development container.
/// Two paths leave `roles/`: the container host's converge installs and starts the Schedule run reporter in each
/// running container, and the model forwarder's reconcile refreshes running Instances' model settings. Each named
/// function must exist; a rename fails the guard until this list follows it.
const CALL_SITES: &[(&str, &[&str])] = &[
    (
        "crates/agent/src/executor/schedules/mod.rs",
        &[
            "converge_reporter",
            "ensure_reporter",
            "refresh_hooks",
            "shared_orbit_directory",
        ],
    ),
    (
        "crates/agent/src/executor/schedules/guest.rs",
        &[
            "meta",
            "read",
            "write",
            "make_dir",
            "chmod",
            "list",
            "start_reporter",
            "activate_reporter",
            "run_until",
        ],
    ),
    (
        "crates/agent/src/executor/instance/mod.rs",
        &[
            "sync_model_forwarding",
            "sync_project_model_forwarding",
            "wait_systemd",
            "wait_systemd_with",
            "system_state",
        ],
    ),
    (
        "crates/agent/src/executor/instance/rebind.rs",
        &[
            "sync_running_model_env",
            "sync_running_model_env_changed",
            "restart_conn_if_changed",
            "sync_model_env",
            "sync_model_files",
            "provision",
            "holds_foreign_credential",
        ],
    ),
    (
        "crates/agent/src/executor/instance/incus.rs",
        &["exec", "exec_in", "exec_status", "run"],
    ),
];

/// Runtime payloads a role installs but does not run to provision: attributed to their owner, not scanned.
struct Payload {
    file: &'static str,
    owner: &'static str,
    reason: &'static str,
    test: &'static str,
}

const PAYLOADS: &[Payload] = &[Payload {
    file: "crates/agent/src/executor/schedules/reporter.rs",
    owner: "Schedules",
    reason: "the run reporter's script and its path-triggered unit run in the container whenever a Schedule run ends, \
             to send the run's record to the agent; role converge only installs and starts it",
    test: "the_units_watch_the_runs_folder_and_the_socket_folder",
}];

/// Folders whose every file is provisioning content the agent installs or runs.
const CONTENT_SCOPE: &[&str] = &["crates/agent/assets", "node"];

/// A shell, absolute or bare.
const SHELL: &str = r"(?:/usr)?(?:/bin/)?(?:ba|da)?sh";

/// A shell literal in Rust: a program name, wherever the argument list is put together.
static PROGRAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r#""{SHELL}""#)).expect("program pattern"));

/// A shell named as configuration, not run: the login shell `useradd --shell /bin/bash` sets, or the value of an
/// environment variable (`.env("VP_SELF_SETUP_SHELL", "sh")`) that names a profile format.
static LOGIN_SHELL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?:"--shell"\s*,\s*|\.env\(\s*"[A-Z0-9_]+"\s*,\s*)"{SHELL}""#
    ))
    .expect("login pattern")
});

/// A shell command line: `sh -c`, `sh -eu -c`, `bash -euc`.
static INLINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?:^|[\s;&|'"(=+!@:\-]){SHELL}(?:\s+-[A-Za-z]+)*\s+-[A-Za-z]*c[A-Za-z]*(?:\s|$|['"\\])"#
    ))
    .expect("inline pattern")
});

/// A unit command that starts a shell, with or without `-c`.
static UNIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"Exec[A-Za-z]*=[-+!@:]*{SHELL}(?:\s|$|')")).expect("unit pattern")
});

/// Building a `Step::Script`; a pattern that reads one ends in `..` and is left out by [`builds_script`].
static SCRIPT_STEP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bStep::Script\s*\{").expect("step pattern"));

/// An embedded file: its path, either relative to the source or after `CARGO_MANIFEST_DIR`.
static INCLUDE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"include_(?:str|bytes)!\s*\(\s*(concat!\s*\(\s*env!\s*\(\s*"CARGO_MANIFEST_DIR"\s*\)\s*,\s*)?"([^"]+)""#)
        .expect("include pattern")
});

/// The 1-based lines of every shell in a provisioning file's text.
fn content_shells(text: &str) -> Vec<usize> {
    let mut at: Vec<usize> = INLINE
        .find_iter(text)
        .chain(UNIT.find_iter(text))
        .map(|m| m.start())
        .collect();
    if text.starts_with("#!") {
        at.push(0);
    }
    lines(text, at)
}

/// The 1-based lines of every shell in Rust source, test code and comments already blanked.
fn rust_shells(code: &str) -> Vec<usize> {
    let logins: Vec<usize> = LOGIN_SHELL.find_iter(code).map(|m| m.end()).collect();
    let at = PROGRAM
        .find_iter(code)
        .filter(|m| !logins.contains(&m.end()))
        .chain(INLINE.find_iter(code))
        .chain(UNIT.find_iter(code))
        .chain(
            SCRIPT_STEP
                .find_iter(code)
                .filter(|m| builds_script(code, m.end())),
        )
        .map(|m| m.start())
        .collect();
    lines(code, at)
}

/// One line per shell: an argument list or a unit line that names a shell twice is one shell.
fn lines(text: &str, at: Vec<usize>) -> Vec<usize> {
    let mut lines: Vec<usize> = at
        .into_iter()
        .map(|pos| text[..pos].matches('\n').count() + 1)
        .collect();
    lines.sort_unstable();
    lines.dedup();
    lines
}

/// Whether the `Step::Script {` ending at `open` builds a step, rather than a pattern (`{ body, .. }`) that reads one.
fn builds_script(code: &str, open: usize) -> bool {
    let end = item_end(code.as_bytes(), open - 1);
    !code[open..end].contains("..")
}

/// Rust source with comments and `#[cfg(test)]` items blanked out, keeping newlines so lines still count.
fn production(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = bytes.to_vec();
    let mut i = 0;
    while i < bytes.len() {
        let end = if source[i..].starts_with("#[cfg(test)]") {
            item_end(bytes, i + "#[cfg(test)]".len())
        } else if source[i..].starts_with("//") {
            source[i..].find('\n').map_or(bytes.len(), |n| i + n)
        } else if source[i..].starts_with("/*") {
            source[i + 2..]
                .find("*/")
                .map_or(bytes.len(), |n| i + n + 4)
        } else {
            i = skip_literal(bytes, i).unwrap_or(i + 1);
            continue;
        };
        for b in &mut out[i..end] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
        i = end;
    }
    String::from_utf8(out).expect("blanking ASCII keeps UTF-8 boundaries")
}

/// The end of a string, raw string or char literal starting at `i`, or `None` when none starts there.
fn skip_literal(bytes: &[u8], i: usize) -> Option<usize> {
    let rest = &bytes[i..];
    let raw = rest.strip_prefix(b"br").or_else(|| rest.strip_prefix(b"r"));
    if let Some(raw) =
        raw.filter(|_| i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
    {
        let hashes = raw.iter().take_while(|&&b| b == b'#').count();
        if raw.get(hashes) == Some(&b'"') {
            let start = i + (rest.len() - raw.len()) + hashes + 1;
            let mut close = vec![b'"'];
            close.extend(std::iter::repeat_n(b'#', hashes));
            return Some(
                bytes[start..]
                    .windows(close.len())
                    .position(|w| w == close.as_slice())
                    .map_or(bytes.len(), |n| start + n + close.len()),
            );
        }
    }
    match bytes[i] {
        b'"' => {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'"' {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            Some((j + 1).min(bytes.len()))
        }
        // A char literal ('x', '\n', '\''), not a lifetime ('a).
        b'\'' if bytes.get(i + 2) == Some(&b'\'') => Some(i + 3),
        b'\'' if bytes.get(i + 1) == Some(&b'\\') => {
            Some(i + 3 + bytes[i + 2..].iter().position(|&b| b == b'\'')?)
        }
        _ => None,
    }
}

/// The end of the item that starts at `i`: its `;` at depth 0, or its closing brace.
fn item_end(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < bytes.len() {
        if let Some(end) = skip_literal(bytes, i) {
            i = end;
            continue;
        }
        match bytes[i] {
            b'{' => depth += 1,
            b'}' if depth <= 1 => return i + 1,
            b'}' => depth -= 1,
            b';' if depth == 0 => return i + 1,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// The given functions' bodies in `code`, everything else blanked; or the names that no function in `code` has.
fn call_site_code(code: &str, functions: &[&str]) -> Result<String, Vec<String>> {
    let mut kept: String = code
        .bytes()
        .map(|b| if b == b'\n' { '\n' } else { ' ' })
        .collect();
    let mut missing = Vec::new();
    for function in functions {
        let found: Vec<usize> = code
            .match_indices(&format!("fn {function}("))
            .map(|(at, _)| at)
            .filter(|&at| at == 0 || !code.as_bytes()[at - 1].is_ascii_alphanumeric())
            .collect();
        if found.is_empty() {
            missing.push((*function).to_owned());
        }
        for start in found {
            let end = item_end(code.as_bytes(), start);
            kept.replace_range(start..end, &code[start..end]);
        }
    }
    if missing.is_empty() {
        Ok(kept)
    } else {
        Err(missing)
    }
}

/// The folder of the crate that owns `file`: the nearest ancestor holding a `Cargo.toml`, which is what
/// `CARGO_MANIFEST_DIR` names when that crate compiles.
fn crate_root(file: &Path) -> PathBuf {
    file.ancestors()
        .skip(1)
        .find(|dir| dir.join("Cargo.toml").is_file())
        .expect("every scanned source belongs to a crate")
        .to_owned()
}

/// Test code and documentation, which the guard does not read.
fn out_of_scope(relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    relative
        .split('/')
        .any(|part| matches!(part, "tests" | "fixtures" | "testdata" | "target"))
        || name.ends_with("tests.rs")
        || name.starts_with("fake")
        || name.ends_with(".md")
}

fn walk(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("readable folder entry").path();
        if path.is_dir() {
            walk(&path, files);
        } else {
            files.push(path);
        }
    }
}

/// Every shell in scope, per repository-relative file.
fn scan(root: &Path) -> BTreeMap<String, Vec<usize>> {
    let relative = |path: &Path| {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        path.strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/")
    };
    let mut found = BTreeMap::new();
    let mut record = |file: String, hits: Vec<usize>| {
        if !hits.is_empty() {
            found.insert(file, hits);
        }
    };
    let mut embedded = Vec::new();
    for folder in RUST_SCOPE {
        let mut files = Vec::new();
        walk(&root.join(folder), &mut files);
        for file in files {
            let name = relative(&file);
            if out_of_scope(&name) || !name.ends_with(".rs") {
                continue;
            }
            let code = production(&fs::read_to_string(&file).expect("readable source"));
            for include in INCLUDE.captures_iter(&code) {
                let base = if include.get(1).is_some() {
                    crate_root(&file)
                } else {
                    file.parent().expect("a source has a folder").to_owned()
                };
                embedded.push(base.join(include[2].trim_start_matches('/')));
            }
            record(name, rust_shells(&code));
        }
    }
    for (file, functions) in CALL_SITES {
        let code = production(&fs::read_to_string(root.join(file)).expect("readable call site"));
        match call_site_code(&code, functions) {
            Ok(kept) => record((*file).to_owned(), rust_shells(&kept)),
            Err(missing) => panic!("{file}: no fn {missing:?}; update CALL_SITES"),
        }
    }
    for folder in CONTENT_SCOPE {
        walk(&root.join(folder), &mut embedded);
    }
    embedded.sort();
    embedded.dedup_by(|a, b| relative(a) == relative(b));
    for file in embedded {
        let name = relative(&file);
        if out_of_scope(&name) {
            continue;
        }
        let text = String::from_utf8_lossy(
            &fs::read(&file).unwrap_or_else(|e| panic!("embedded file {}: {e}", file.display())),
        )
        .into_owned();
        let mut hits = content_shells(&text);
        // A script is a shell however it is written; count it once, at its first line.
        if name.ends_with(".sh") || name.starts_with("node/") {
            hits = vec![1];
        }
        record(name, hits);
    }
    found
}

#[test]
fn provisioning_shell_is_only_the_reviewed_exceptions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root");
    let found = scan(&root);
    let mut problems = Vec::new();
    for (file, lines) in &found {
        let allowed = EXCEPTIONS
            .iter()
            .find(|e| e.file == file)
            .map_or(0, |e| e.shells);
        if lines.len() != allowed {
            let at: Vec<String> = lines.iter().map(|line| format!("{file}:{line}")).collect();
            problems.push(format!(
                "{file}: {} shell(s), {allowed} reviewed\n    {}",
                lines.len(),
                at.join("\n    ")
            ));
        }
    }
    for payload in PAYLOADS {
        let source = fs::read_to_string(root.join(payload.file)).expect("readable payload");
        assert!(
            !payload.owner.is_empty()
                && !payload.reason.is_empty()
                && source.contains(&format!("fn {}(", payload.test)),
            "{}: a payload names its owner, its reason and an existing test",
            payload.file
        );
    }
    for exception in EXCEPTIONS {
        assert!(
            ![exception.owner, exception.reason, exception.tests].contains(&""),
            "{}: an exception names its owner, reason and tests",
            exception.file
        );
        if !found.contains_key(exception.file) {
            problems.push(format!(
                "{}: reviewed, but no shell is left; remove its row",
                exception.file
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "unreviewed provisioning shell; convert it to typed steps:\n{}",
        problems.join("\n")
    );
}

// ------------------------------------------------------------------ the guard's own regressions

fn rust(source: &str) -> usize {
    rust_shells(&production(source)).len()
}

#[test]
fn provisioning_shells_are_found() {
    for source in [
        r#"exec(p, n, 30, &["sh", "-c", SCRIPT, "sh", path])"#,
        r#"exec(p, n, 30, &["bash", "-euc", &script, "bash", sha])"#,
        r#"let argv = vec!["sh", "-eu", "-c", PREPARE, "sh"];"#,
        r#"Command::new("/bin/sh").args(["-c", &snippet]).status()"#,
        r#"argv.extend(["/bin/bash".into(), "-eu".into(), "-c".into(), LAUNCH.into()]);"#,
        // Split across expressions.
        r#"const SHELL: &str = "sh";"#,
        r#"command.env(key, "sh")"#,
        r#"let program = if quiet { "dash" } else { other };"#,
        // Command lines and units inside strings.
        r#"format!("sudo -n sh -c {}", quote(script))"#,
        r#"const S: &str = "runuser -u agent -- bash -euc 'git fetch'";"#,
        r#"const S: &str = r"nohup flock -n $lock sh -eu -c 'find $1 -delete' sh";"#,
        r#"format!("[Service]\nExecStart=/bin/sh -eu -c '{script}'\n")"#,
        r#"format!("ExecStopPost=+/bin/sh {} {runs}", stop)"#,
        r#"const UNIT: &str = "[Service]\nExecStart=/bin/bash /usr/local/libexec/setup\n";"#,
        // The generic script step.
        r#"steps.push(Step::Script { name: "caddy-binary", body: BINARY, args, user: None });"#,
        "fn script(name: &'static str, body: &'static str) -> Step {\n    Step::Script {\n        name,\n        body,\n        args: Vec::new(),\n        user: None,\n    }\n}",
    ] {
        assert_eq!(rust(source), 1, "{source}");
    }
    for text in [
        "[Service]\nExecStartPre=-/bin/sh -c 'mkdir -p /run/x'\n",
        "printf '%s' x > /etc/x\nflock -n /run/l sh -eu -c 'true'\n",
        "#!/bin/sh\nset -eu\n",
    ] {
        assert_eq!(content_shells(text).len(), 1, "{text}");
    }
}

#[test]
fn what_does_not_provision_through_a_shell_is_left_alone() {
    for source in [
        // Comments and documentation.
        "/// An embedded script from `node/scripts/`, run with `sh -c`.\nfn f() {}",
        "// ExecStart=/bin/sh -c 'x'\nfn f() {}",
        "/* \"bash\" -euc */ fn f() {}",
        // Test code.
        "#[cfg(test)]\nmod tests {\n    fn t() { Command::new(\"sh\").args([\"-c\", \"exit 0\"]); }\n}\n",
        "#[cfg(test)]\nconst UNIT: &str = \"ExecStart=/bin/sh -c x\";\n",
        // A login shell and a `-c` that is not a shell's.
        r#"run(host, &["/usr/sbin/useradd", "--create-home", "--shell", "/bin/bash", "--", user], 30)"#,
        r#"setup.env("VP_SELF_SETUP_SHELL", "sh").env("VP_SELF_SETUP_NO_MODIFY_PATH", "1")"#,
        r#"host_command("stat", &["-f", "-c", "%T", "--", path])"#,
        r#"const PRIORITY: &[&str] = &["/usr/bin/nice", "-n", "19", "/usr/bin/ionice", "-c", "3"];"#,
        // Words and paths that merely contain `sh`.
        r#"const UNIT: &str = "ExecStart=/opt/orbit/bin/flush --config /etc/x";"#,
        r#"let s = "refresh -c config"; let t = "ssh"; let u = "shell";"#,
        // Reading a script step, not building one.
        r#"matches!(step, Step::Script { .. })"#,
        "match step {\n    Step::Script {\n        body, args, user, ..\n    } => run(body),\n}",
    ] {
        assert_eq!(rust(source), 0, "{source}");
    }
    assert!(content_shells("[Service]\nExecStart=/opt/orbit/caddy run --resume\n").is_empty());
    for path in [
        "crates/agent/src/executor/roles/runtime/tests.rs",
        "crates/incus/src/image_tests.rs",
        "crates/incus/src/fake.rs",
        "crates/agent/src/executor/processes/fixtures/x.txt",
        "node/README.md",
    ] {
        assert!(out_of_scope(path), "{path}");
    }
}

#[test]
fn every_named_call_site_function_must_exist() {
    let code = "fn ensure_reporter(&mut self) { self.start(); }\nfn shared_orbit_directory() {}\n";
    let kept = call_site_code(code, &["ensure_reporter", "shared_orbit_directory"]).unwrap();
    assert!(kept.contains("self.start()"));
    // A rename leaves the old name unfound, and each missing name is reported.
    let renamed = code.replace("fn ensure_reporter(", "fn install_reporter(");
    assert_eq!(
        call_site_code(
            &renamed,
            &[
                "ensure_reporter",
                "shared_orbit_directory",
                "start_reporter"
            ]
        ),
        Err(vec![
            "ensure_reporter".to_owned(),
            "start_reporter".to_owned()
        ])
    );
    // A longer name that ends in a listed one does not count.
    assert_eq!(
        call_site_code("fn rerun(x) {}", &["run"]),
        Err(vec!["run".to_owned()])
    );
}

#[test]
fn an_included_path_after_cargo_manifest_dir_resolves_in_its_own_crate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    assert_eq!(
        crate_root(&root.join("crates/host/src/lib.rs")),
        root.join("crates/host")
    );
    assert_eq!(
        crate_root(&root.join("crates/agent/src/executor/roles/caddy.rs")),
        root.join("crates/agent")
    );
}

#[test]
fn test_items_are_blanked_without_hiding_code_after_them() {
    let source = "#[cfg(test)]\nmod tests {\n    const S: &str = \"}\";\n    const R: &str = r#\"}{\"#;\n    const C: char = '}';\n    fn f() { [\"sh\", \"-c\", \"x\"]; }\n}\nfn after() { exec(&[\"sh\", \"-c\", \"y\"]); }\n";
    assert_eq!(rust_shells(&production(source)), vec![8]);
}
