//! The extension boundary: each extension is its own crate (`crates/ext-<name>`). Core crates never depend on one.
//! The Hub is the one composition point: it names each extension crate on exactly one line,
//! `<crate>::register(&mut registry);` in `src/extensions.rs`, and nowhere else.

use std::{
    fs,
    path::{Path, PathBuf},
};

const SECTIONS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the Hub lives in crates/")
        .to_path_buf()
}

fn is_extension(dir: &str) -> bool {
    dir.starts_with("ext-")
}

fn sources(path: &Path, output: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, output);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            output.push(path);
        }
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `line` holds `ident` as a whole identifier, not as part of a longer one.
fn names(line: &str, ident: &str) -> bool {
    line.match_indices(ident).any(|(at, _)| {
        !line[..at].chars().next_back().is_some_and(is_ident)
            && !line[at + ident.len()..]
                .chars()
                .next()
                .is_some_and(is_ident)
    })
}

/// `source` with each comment replaced by a space. Line breaks and literals stay as they are.
fn without_comments(source: &str) -> String {
    let mut code = String::with_capacity(source.len());
    let mut rest = source;
    while !rest.is_empty() {
        let len = if rest.starts_with("//") {
            let len = rest.find('\n').unwrap_or(rest.len());
            code.push(' ');
            len
        } else if rest.starts_with("/*") {
            let len = block_comment_len(rest);
            code.push(' ');
            code.extend(rest[..len].chars().filter(|&c| c == '\n'));
            len
        } else {
            let len = token_len(rest);
            code.push_str(&rest[..len]);
            len
        };
        rest = &rest[len..];
    }
    code
}

/// The length of the block comment that `source` starts with, including the comments nested in it.
fn block_comment_len(source: &str) -> usize {
    let mut depth = 0;
    let mut at = 0;
    while at < source.len() {
        let rest = &source[at..];
        if rest.starts_with("/*") {
            depth += 1;
            at += 2;
        } else if rest.starts_with("*/") {
            depth -= 1;
            at += 2;
            if depth == 0 {
                return at;
            }
        } else {
            at += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    source.len()
}

/// The length of the literal, word or single character that `source` starts with. A comment marker or a quote inside
/// a literal is part of that literal.
fn token_len(source: &str) -> usize {
    let word = source.find(|c| !is_ident(c)).unwrap_or(source.len());
    if word > 0 {
        let after = &source[word..];
        let hashes = after.len() - after.trim_start_matches('#').len();
        if matches!(&source[..word], "r" | "br" | "cr") && after[hashes..].starts_with('"') {
            let body = word + hashes + 1;
            let end = format!("\"{}", "#".repeat(hashes));
            return source[body..]
                .find(&end)
                .map_or(source.len(), |at| body + at + end.len());
        }
        return word;
    }
    let mut chars = source.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some('"'), ..) => quoted_len(source, '"'),
        // A character literal is one character or an escape between quotes. Any other `'` starts a lifetime.
        (Some('\''), Some('\\'), _) | (Some('\''), _, Some('\'')) => quoted_len(source, '\''),
        (first, ..) => first.map_or(0, char::len_utf8),
    }
}

/// The length of the literal between two `quote`s that `source` starts with. A backslash escapes the next character.
fn quoted_len(source: &str, quote: char) -> usize {
    let mut escaped = false;
    for (at, c) in source.char_indices().skip(1) {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return at + c.len_utf8();
        }
    }
    source.len()
}

/// The first polling timer that the code in `source` names outside comments, with its line.
fn polling_timer(source: &str) -> Option<(&'static str, String)> {
    without_comments(source).lines().find_map(|line| {
        ["sleep", "sleep_until", "interval", "interval_at"]
            .into_iter()
            .find(|timer| names(line, timer))
            .map(|timer| (timer, line.to_owned()))
    })
}

fn manifest(dir: &Path) -> toml::Table {
    fs::read_to_string(dir.join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap()
}

/// The `(name, directory)` of every dependency of a manifest, in any section, that is an extension crate.
fn extension_dependencies(manifest: &toml::Table) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for section in SECTIONS {
        let Some(table) = manifest.get(section).and_then(toml::Value::as_table) else {
            continue;
        };
        for (name, dependency) in table {
            let Some(path) = dependency.get("path").and_then(toml::Value::as_str) else {
                continue;
            };
            let dir = Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if is_extension(dir) {
                found.push((name.clone(), dir.to_owned()));
            }
        }
    }
    found
}

fn crate_dirs() -> Vec<(String, PathBuf)> {
    let mut dirs: Vec<_> = fs::read_dir(crates_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("Cargo.toml").is_file())
        .map(|p| (p.file_name().unwrap().to_str().unwrap().to_owned(), p))
        .collect();
    dirs.sort();
    dirs
}

#[test]
fn a_name_inside_a_longer_identifier_does_not_count() {
    assert!(names(
        "orbit_ext_a::register(&mut registry);",
        "orbit_ext_a"
    ));
    assert!(!names(
        "orbit_ext_a_b::register(&mut registry);",
        "orbit_ext_a"
    ));
    assert!(!names("my_orbit_ext_a", "orbit_ext_a"));
}

#[test]
fn a_polling_timer_named_in_a_comment_does_not_count() {
    for source in [
        "// The interval is fixed.",
        "/// Never call `sleep` here.\nfn run() {}",
        "//! No sleep_until, no interval_at.",
        "run(); // then sleep",
        "/* sleep_until */ run();",
        "/** interval_at */\nfn run() {}",
        "/* outer /* sleep_until */ interval_at */ run();",
        "/* outer\n/* sleep */\ninterval\n*/ run();",
        "/* a \" quote */ run(); // sleep",
        "let quote = '\"'; // sleep",
        "let quote = '\\''; // sleep",
        "fn run<'a>(name: &'a str) {} // sleep",
        "let text = \"a \\\" quote\"; // sleep",
        "let text = r\"a \\\"; // sleep",
        "let text = r#\"a \" quote\"#; // sleep",
        "/* sleep never closes",
    ] {
        assert_eq!(polling_timer(source), None, "{source}");
    }
}

#[test]
fn a_polling_timer_in_code_counts_beside_comments_and_literals() {
    for timer in ["sleep", "sleep_until", "interval", "interval_at"] {
        for source in [
            format!("{timer}(at).await;"),
            format!("{timer}(at).await; // wait"),
            format!("/* wait */ {timer}(at).await;"),
            format!("/* outer /* inner */ outer */ {timer}(at).await;"),
            format!("/* wait\n*/ {timer}(at).await;"),
            format!("// wait\n{timer}(at).await;"),
            format!("time::/* wait */{timer}(at).await;"),
            format!("get(\"http://hub\"); {timer}(at).await;"),
            format!("get(\"/*\"); {timer}(at).await;"),
            format!("get(\"\\\"//\"); {timer}(at).await;"),
            format!("get(b\"//\"); {timer}(at).await;"),
            format!("get(r\"\\\"); {timer}(at).await; // \""),
            format!("get(r#\"\" // /*\"#); {timer}(at).await;"),
            format!("get(br##\"\"# /*\"##); {timer}(at).await;"),
            format!("get('\"', \"//\"); {timer}(at).await;"),
            format!("get::<'a>(\"/*\"); {timer}(at).await;"),
            format!("get(r#type, \"//\"); {timer}(at).await;"),
        ] {
            let found = polling_timer(&source).map(|(name, _)| name);
            assert_eq!(found, Some(timer), "{source}");
        }
    }
}

#[test]
fn no_core_crate_depends_on_an_extension_crate() {
    for (dir, path) in crate_dirs() {
        if is_extension(&dir) || dir == "hub" {
            continue;
        }
        let found = extension_dependencies(&manifest(&path));
        assert!(
            found.is_empty(),
            "core crate {dir} depends on extension crates {found:?}; only the Hub's registration point may"
        );
    }
}

#[test]
fn the_hub_composes_every_extension_crate() {
    let composed: Vec<_> = extension_dependencies(&manifest(Path::new(env!("CARGO_MANIFEST_DIR"))))
        .into_iter()
        .map(|(_, dir)| dir)
        .collect();
    for (dir, _) in crate_dirs() {
        if is_extension(&dir) {
            assert!(
                composed.contains(&dir),
                "extension crate {dir} is not registered in the Hub"
            );
        }
    }
}

#[test]
fn the_hub_names_each_extension_only_at_its_registration_line() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    sources(&root.join("src"), &mut files);
    for (name, _) in extension_dependencies(&manifest(root)) {
        let module = name.replace('-', "_");
        let expected = format!("{module}::register(&mut registry);");
        let mut count = 0;
        for path in &files {
            for line in fs::read_to_string(path)
                .unwrap()
                .lines()
                .filter(|line| names(line, &module))
            {
                assert_eq!(
                    path,
                    &root.join("src/extensions.rs"),
                    "{} names {module}: {line}",
                    path.display()
                );
                assert_eq!(line.trim(), expected);
                count += 1;
            }
        }
        assert_eq!(count, 1, "{name} must have one registration");
    }
}

#[test]
fn no_core_crate_pulls_extension_source_in_by_path() {
    let mut files = Vec::new();
    for (dir, path) in crate_dirs() {
        if !is_extension(&dir) {
            sources(&path.join("src"), &mut files);
        }
    }
    for path in &files {
        for line in fs::read_to_string(path).unwrap().lines() {
            let loads = line.contains("#[path")
                || line.contains("include!")
                || line.contains("include_str!")
                || line.contains("include_bytes!");
            assert!(
                !(loads && line.contains("ext-")),
                "{} loads extension source by path: {line}",
                path.display()
            );
        }
    }
}

#[test]
fn extensions_expose_tools_through_named_http_routes() {
    let source = fs::read_to_string(crates_dir().join("extension/src/lib.rs")).unwrap();
    for line in source.lines() {
        assert!(
            !line.trim_start().starts_with("fn tools(")
                && !names(line, "ToolCall")
                && !names(line, "ToolResult"),
            "extension tool dispatch must use the HTTP router: {line}"
        );
    }
}

#[test]
fn no_core_node_role_names_an_extension_workload() {
    let core_roles = orbit_proto::ROLES
        .iter()
        .chain(orbit_proto::SINGLETON_ROLES)
        .chain(orbit_proto::IMMUTABLE_ROLES)
        .copied()
        .chain(
            orbit_proto::ROLE_CONFLICT_PAIRS
                .iter()
                .flat_map(|&(a, b)| [a, b]),
        );
    let workloads = [
        "ci-runner",
        "metrics",
        "analytics",
        "ai-router",
        "vault",
        "tasks",
        "conn",
        "documents",
    ];
    for role in core_roles {
        assert!(
            !workloads.contains(&role),
            "core node role {role} names an extension workload; use an extension-managed Docker Process"
        );
    }
}

#[test]
fn vault_sync_uses_no_polling_timers() {
    let mut files = Vec::new();
    sources(&crates_dir().join("ext-vault/src"), &mut files);
    files.push(crates_dir().join("hub/src/extensions.rs"));
    assert_no_polling_timers(&files);
}

#[test]
fn tasks_maintenance_and_auto_merge_use_no_polling_timers() {
    let mut files = Vec::new();
    // The rest of Tasks waits on timers of its own; its maintenance and merge policy only run on the shared schedule.
    files.push(crates_dir().join("ext-tasks/src/maintenance.rs"));
    sources(&crates_dir().join("ext-tasks/src/maintenance"), &mut files);
    files.push(crates_dir().join("hub-projects/src/api/github.rs"));
    files.push(crates_dir().join("hub-projects/src/api/github/merge_events.rs"));
    assert_no_polling_timers(&files);
}

fn assert_no_polling_timers(files: &[PathBuf]) {
    for path in files {
        let found = polling_timer(&fs::read_to_string(path).unwrap());
        if let Some((timer, line)) = found {
            panic!("{} names {timer}: {line}", path.display());
        }
    }
}
