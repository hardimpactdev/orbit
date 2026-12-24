//! The extension boundary: each extension is its own crate (`crates/ext-<name>`). Core crates never depend on one.
//! The Gateway is the one composition point: it names each extension crate on exactly one line,
//! `<crate>::register(&mut registry);` in `src/extensions.rs`, and nowhere else.

use std::{
    fs,
    path::{Path, PathBuf},
};

const SECTIONS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the gateway lives in crates/")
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

/// Whether `line` holds `ident` as a whole identifier, not as part of a longer one.
fn names(line: &str, ident: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    line.match_indices(ident).any(|(at, _)| {
        !line[..at].chars().next_back().is_some_and(is_ident)
            && !line[at + ident.len()..]
                .chars()
                .next()
                .is_some_and(is_ident)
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
fn no_core_crate_depends_on_an_extension_crate() {
    for (dir, path) in crate_dirs() {
        if is_extension(&dir) || dir == "gateway" {
            continue;
        }
        let found = extension_dependencies(&manifest(&path));
        assert!(
            found.is_empty(),
            "core crate {dir} depends on extension crates {found:?}; only the Gateway's registration point may"
        );
    }
}

#[test]
fn the_gateway_composes_every_extension_crate() {
    let composed: Vec<_> = extension_dependencies(&manifest(Path::new(env!("CARGO_MANIFEST_DIR"))))
        .into_iter()
        .map(|(_, dir)| dir)
        .collect();
    for (dir, _) in crate_dirs() {
        if is_extension(&dir) {
            assert!(
                composed.contains(&dir),
                "extension crate {dir} is not registered in the Gateway"
            );
        }
    }
}

#[test]
fn the_gateway_names_each_extension_only_at_its_registration_line() {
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
    files.push(crates_dir().join("gateway/src/extensions.rs"));
    assert_no_polling_timers(&files);
}

#[test]
fn tasks_maintenance_and_auto_merge_use_no_polling_timers() {
    let mut files = Vec::new();
    // The rest of Tasks waits on timers of its own; its maintenance and merge policy only run on the shared schedule.
    files.push(crates_dir().join("ext-tasks/src/maintenance.rs"));
    sources(&crates_dir().join("ext-tasks/src/maintenance"), &mut files);
    files.push(crates_dir().join("gateway-projects/src/api/github.rs"));
    files.push(crates_dir().join("gateway-projects/src/api/github/merge_events.rs"));
    assert_no_polling_timers(&files);
}

fn assert_no_polling_timers(files: &[PathBuf]) {
    for path in files {
        for line in fs::read_to_string(path).unwrap().lines() {
            for timer in ["sleep", "sleep_until", "interval", "interval_at"] {
                assert!(
                    !names(line, timer),
                    "{} names {timer}: {line}",
                    path.display()
                );
            }
        }
    }
}
