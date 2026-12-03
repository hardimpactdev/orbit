//! Resolve a Vite+ Node selection in one guest working directory.

use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::at::{At, objects};
use crate::{Failure, System, bounded, invalid, parse, strings};

static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{1,6}\.[0-9]{1,6}\.[0-9]{1,6}$").unwrap());

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Context {
    at: At,
    uid: u32,
    gid: u32,
    home: String,
    store: String,
    cache: String,
    directory: String,
    vite: String,
    version_hint: Option<String>,
}

/// One version and its provenance as reported by Vite+.
#[derive(Debug, Deserialize, Serialize)]
pub struct ViteNodeSelection {
    version: String,
    bin_path: String,
    source: String,
    source_path: Option<String>,
}

#[derive(Deserialize)]
struct ToolReply {
    node: ViteNodeSelection,
}

/// Read Vite+'s Node selection under the admitted guest account.
///
/// # Errors
/// Refuses invalid input, stale guests, command failure and selections outside the private store.
pub fn vite_node_select(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<ViteNodeSelection, Failure> {
    if !objects(input, &[&["at"], &["at", "instance"]]) {
        return Err(invalid("the local guest must be an object"));
    }
    let input: Context = parse(input)?;
    let failed = || {
        Failure::new(
            "vite.node_unavailable",
            "Vite+ could not resolve the guest Node executable",
        )
    };
    if !input.at.valid()
        || [0, u32::MAX].contains(&input.uid)
        || [0, u32::MAX].contains(&input.gid)
        || [
            &input.home,
            &input.store,
            &input.cache,
            &input.directory,
            &input.vite,
        ]
        .into_iter()
        .any(|path| !bounded(path))
        || Path::new(&input.vite)
            .file_name()
            .is_none_or(|name| name != "vp")
        || input
            .version_hint
            .as_ref()
            .is_some_and(|hint| hint.len() > 256 || hint.chars().any(char::is_control))
    {
        return Err(invalid("guest Vite+ context"));
    }
    let limit = Duration::from_secs(30);
    let query = |argv: &[String]| At::query_local(system, Duration::from_secs(5), argv);
    let guest = input.at.guest_with(system, query).map_err(|_| failed())?;
    let mut args = strings(&[
        "/usr/bin/setpriv",
        "--reuid",
        &input.uid.to_string(),
        "--regid",
        &input.gid.to_string(),
        "--init-groups",
        "--",
        "/usr/bin/env",
        "--chdir",
        &input.directory,
        &format!("HOME={}", input.home),
        &format!("VP_HOME={}", input.store),
        &format!("TMPDIR={}", input.cache),
        "VP_NO_UPDATE_CHECK=1",
        "PATH=/usr/bin:/bin",
    ]);
    if let Some(hint) = &input.version_hint {
        args.push(format!("VP_NODE_VERSION={hint}"));
    }
    args.extend(strings(&[&input.vite, "env", "current", "node", "--json"]));
    let argv = input.at.exec_local(limit, &args);
    input.at.still_with(&guest, query).map_err(|_| failed())?;
    let output = system
        .exec_bounded_diagnostics(32, &argv, 32 * 1024)
        .map_err(|_| failed())?;
    let diagnostic = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    if output.code != Some(0)
        || (diagnostic.contains("invalid")
            && (diagnostic.contains("version") || diagnostic.contains("node")))
    {
        return Err(failed());
    }
    input.at.still_with(&guest, query).map_err(|_| failed())?;
    let reply: ToolReply = serde_json::from_slice(&output.stdout).map_err(|_| failed())?;
    let node = reply.node;
    if !VERSION.is_match(&node.version)
        || !bounded(&node.bin_path)
        || !Path::new(&node.bin_path).starts_with(Path::new(&input.store).join("js_runtime"))
        || node.source.is_empty()
        || node.source.len() > 64
        || node.source.chars().any(char::is_control)
        || node.source_path.as_ref().is_some_and(|path| !bounded(path))
    {
        return Err(failed());
    }
    Ok(node)
}
