//! Generates the command table: each API operation's command name (`route:create`), which Activity
//! records. The name is the title of the operation's page in `docs/api`; an operation that has no
//! page yet takes its openapi `operationId` with `:` for `-`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

fn main() {
    println!("cargo::rerun-if-changed=database/migrations");
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
    println!("cargo::rerun-if-changed={}", docs.join("api").display());
    println!(
        "cargo::rerun-if-changed={}",
        docs.join("openapi.json").display()
    );

    // (METHOD, path with every parameter as `{}`) -> command.
    let mut commands = BTreeMap::new();
    let openapi: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(docs.join("openapi.json")).expect("read docs/openapi.json"),
    )
    .expect("docs/openapi.json is JSON");
    for (path, item) in openapi["paths"].as_object().expect("openapi paths") {
        for (method, op) in item.as_object().expect("openapi path item") {
            if let Some(id) = op["operationId"].as_str() {
                commands.insert(
                    (method.to_uppercase(), normalize(path)),
                    id.replace('-', ":"),
                );
            }
        }
    }
    let pages = std::fs::read_dir(docs.join("api")).expect("read docs/api");
    for family in pages.flatten().filter(|e| e.path().is_dir()) {
        for page in std::fs::read_dir(family.path())
            .expect("read a docs/api family")
            .flatten()
        {
            let text = std::fs::read_to_string(page.path()).unwrap_or_default();
            let field = |name: &str| {
                text.lines()
                    .find_map(|l| l.strip_prefix(name))
                    .map(|v| v.trim().trim_matches('"').to_owned())
            };
            let (Some(title), Some(openapi)) = (field("title:"), field("openapi:")) else {
                continue;
            };
            let mut parts = openapi.split_whitespace().skip(1);
            if let (Some(method), Some(path)) = (parts.next(), parts.next()) {
                commands.insert((method.to_uppercase(), normalize(path)), title);
            }
        }
    }

    let mut out =
        String::from("/// (METHOD, path with `{}` for each parameter, command), from the docs.\n");
    out.push_str("pub const COMMANDS: &[(&str, &str, &str)] = &[\n");
    for ((method, path), command) in &commands {
        writeln!(out, "    ({method:?}, {path:?}, {command:?}),").unwrap();
    }
    out.push_str("];\n");
    let dest = Path::new(&std::env::var("OUT_DIR").unwrap()).join("commands.rs");
    std::fs::write(dest, out).expect("write commands.rs");
}

/// `/api/v1/nodes/{node}` -> `/api/v1/nodes/{}`.
fn normalize(path: &str) -> String {
    path.split('/')
        .map(|s| {
            if s.starts_with('{') && s.ends_with('}') {
                "{}"
            } else {
                s
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}
