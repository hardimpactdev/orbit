//! Resolve a Vite+ Node selection in one guest working directory.

use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::at::{At, objects};
use crate::{Exit, Failure, System, bounded, guest::Guest, invalid, parse, strings};

const QUERY: Duration = Duration::from_secs(5);

fn unavailable() -> Failure {
    Failure::new(
        "vite.node_unavailable",
        "Vite+ could not resolve or install the guest Node executable",
    )
}

fn invalid_diagnostic(output: &Exit) -> bool {
    let diagnostic = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    diagnostic.contains("invalid")
        && (diagnostic.contains("version") || diagnostic.contains("node"))
}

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
    let input = Context::parse(input)?;
    let failed = unavailable;
    let query = |argv: &[String]| At::query_local(system, QUERY, argv);
    let guest = input.at.guest_with(system, query).map_err(|_| failed())?;
    let output = input.run(
        system,
        &guest,
        30,
        &[&input.vite, "env", "current", "node", "--json"],
    )?;
    if output.code != Some(0) || invalid_diagnostic(&output) {
        return Err(failed());
    }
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Install {
    context: serde_json::Value,
    version: String,
}

/// Ensure one resolved Vite+ Node version is installed in the guest account's private store.
///
/// # Errors
/// Refuses invalid input, stale guests, command failure and missing executable after installation.
pub fn vite_node_install(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let Install { context, version } = parse(input)?;
    let input = Context::parse(&context)?;
    if !VERSION.is_match(&version) {
        return Err(invalid("guest Vite+ Node version"));
    }
    let query = |argv: &[String]| At::query_local(system, QUERY, argv);
    let guest = input
        .at
        .guest_with(system, query)
        .map_err(|_| unavailable())?;
    let bin = format!("{}/js_runtime/node/{version}/bin/node", input.store);
    if !bounded(&bin) {
        return Err(invalid("guest Vite+ Node executable path"));
    }
    let installed = || match input
        .run(system, &guest, 5, &["/usr/bin/test", "-f", &bin])?
        .code
    {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(unavailable()),
    };
    if installed()? {
        return Ok(0);
    }
    let output = input.run(
        system,
        &guest,
        60,
        &[&input.vite, "env", "install", &version],
    )?;
    if output.code != Some(0) || invalid_diagnostic(&output) || !installed()? {
        return Err(unavailable());
    }
    Ok(1)
}

impl Context {
    fn parse(value: &serde_json::Value) -> Result<Self, Failure> {
        if !objects(value, &[&["at"], &["at", "instance"]]) {
            return Err(invalid("the local guest must be an object"));
        }
        let input: Self = parse(value)?;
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
        Ok(input)
    }

    fn run(
        &self,
        system: &impl System,
        guest: &Guest,
        seconds: u32,
        command: &[&str],
    ) -> Result<Exit, Failure> {
        let query = |argv: &[String]| At::query_local(system, QUERY, argv);
        let mut args = strings(&[
            "/usr/bin/setpriv",
            "--reuid",
            &self.uid.to_string(),
            "--regid",
            &self.gid.to_string(),
            "--init-groups",
            "--",
            "/usr/bin/env",
            "--chdir",
            &self.directory,
            &format!("HOME={}", self.home),
            &format!("VP_HOME={}", self.store),
            &format!("TMPDIR={}", self.cache),
            "VP_NO_UPDATE_CHECK=1",
            "PATH=/usr/bin:/bin",
        ]);
        if let Some(hint) = &self.version_hint {
            args.push(format!("VP_NODE_VERSION={hint}"));
        }
        args.extend(strings(command));
        let argv = self
            .at
            .exec_local(Duration::from_secs(u64::from(seconds)), &args);
        self.at
            .still_with(guest, query)
            .map_err(|_| unavailable())?;
        let output = system
            .exec_bounded_diagnostics(seconds + 2, &argv, 32 * 1024)
            .map_err(|_| unavailable())?;
        self.at
            .still_with(guest, query)
            .map_err(|_| unavailable())?;
        Ok(output)
    }
}
