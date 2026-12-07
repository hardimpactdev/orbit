//! Orbit takes over a node's own Caddy in place: its sites, certificates and upstreams stay as they are.
//!
//! Four actions, in the order a takeover uses them:
//!
//! - `caddy.adopt_inspect` (read only): the node's Caddy unit, its Caddyfile split into the preamble and one part per
//!   site (name, addresses, upstreams, text), and every certificate in its storage (domain, issuer, expiry,
//!   fingerprint). The Gateway records what it answers.
//! - `caddy.adopt`: backs up the Caddy configuration folder and the certificate storage, moves each site block into its
//!   own file in Orbit's sites folder (`adopted-<name>.caddy`) and leaves the preamble in the Caddyfile with an import of
//!   that folder. Before anything live changes, `caddy adapt` of the old and the new configuration must answer the same
//!   JSON: Caddy serves exactly what it served before, so no upstream moves and no certificate is asked for again. The
//!   Caddyfile is then published once over the revision the Gateway inspected (`orbit_host::caddy_publish`: validated
//!   under a reserved name, renamed, one reload), and each site's served certificate must have the fingerprint it had
//!   before. Any failure after the swap puts the backup back with one more reload.
//! - `caddy.adopted_publish`: the adopted sites as the Gateway now wants them (such as one site pointed at another
//!   upstream), validated as a whole and swapped in with one reload.
//! - `caddy.adopt_restore`: the backed-up Caddyfile again, in one validated reload, and Orbit's adopted site files go.
//!
//! After adoption the node's Caddy is the Caddy Orbit's Routes and Router sites publish to ([`caddy::server`]).

pub use orbit_proto::caddyfile;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use chrono::Utc;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::{Context, process, roles::Settings, roles::caddy, route};

/// The prefix of the site files adoption writes into Orbit's sites folder.
pub const SITE_PREFIX: &str = "adopted-";
/// The unit a Debian or Orbit node runs its own Caddy as.
const DEFAULT_UNIT: &str = "caddy.service";
/// The response header a relocated ingress adds, so a watch can tell which node answered a public name.
pub const MARK_HEADER: &str = "Orbit-Ingress";

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `<lib>/adopted-caddy`: the adoption record, its state and the backups.
fn home(s: &Settings) -> String {
    format!("{}/adopted-caddy", s.lib())
}

fn backups(s: &Settings) -> String {
    format!("{}/backups", home(s))
}

fn sites_folder(s: &Settings) -> String {
    format!("{}/caddy/sites", s.etc())
}

/// The file name of an adopted site: its position, then its name with anything outside `[a-z0-9.-]` as `_`. Caddy keeps
/// routes of the same specificity in the order it reads them, and the sites folder is read in name order, so the
/// position keeps the Caddyfile's order.
pub fn file_name(position: usize, name: &str) -> String {
    let slug: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{SITE_PREFIX}{position:03}-{slug}.caddy")
}

/// What `systemctl show` tells about the node's Caddy unit.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unit {
    binary: String,
    config: String,
    user: String,
}

/// Reads `ExecStart`'s binary and `--config`, and `User`, from `systemctl show` output.
fn parse_unit(show: &str) -> Result<Unit, String> {
    let mut binary = None;
    let mut config = None;
    let mut user = String::new();
    for line in show.lines() {
        if let Some(v) = line.strip_prefix("User=") {
            user = v.trim().to_owned();
        }
        if let Some(v) = line.strip_prefix("ExecStart=") {
            binary = v
                .split(';')
                .find_map(|p| p.trim().trim_start_matches("{ ").strip_prefix("path="))
                .map(|p| p.trim().to_owned());
            let argv = v
                .split(';')
                .find_map(|p| p.trim().strip_prefix("argv[]="))
                .unwrap_or_default();
            let words: Vec<&str> = argv.split_whitespace().collect();
            config = words
                .windows(2)
                .find(|w| w[0] == "--config")
                .map(|w| w[1].to_owned());
        }
    }
    let binary = binary.ok_or("the unit has no ExecStart")?;
    let config = config.ok_or("the unit's ExecStart names no --config")?;
    if !binary.starts_with('/') || !config.starts_with('/') {
        return Err("the unit's binary and config must be absolute paths".into());
    }
    Ok(Unit {
        binary,
        config,
        user: if user.is_empty() { "root".into() } else { user },
    })
}

fn account(user: &str) -> Result<(String, String), String> {
    let c = std::ffi::CString::new(user).map_err(|e| e.to_string())?;
    // SAFETY: getpwnam reads a NUL-terminated name and returns a pointer into static storage or null; the fields are
    // copied out before any other call.
    let pw = unsafe { libc::getpwnam(c.as_ptr()) };
    if pw.is_null() {
        return Err(format!("no user {user}"));
    }
    let (home, gid) = unsafe {
        (
            std::ffi::CStr::from_ptr((*pw).pw_dir)
                .to_string_lossy()
                .into_owned(),
            (*pw).pw_gid,
        )
    };
    // SAFETY: as above, for getgrgid.
    let gr = unsafe { libc::getgrgid(gid) };
    if gr.is_null() {
        return Err(format!("no group {gid}"));
    }
    let group = unsafe { std::ffi::CStr::from_ptr((*gr).gr_name) }
        .to_string_lossy()
        .into_owned();
    Ok((home, group))
}

/// The node's own Caddy, as the adoption record will name it.
fn node_server(unit: &str) -> Result<caddy::Server, String> {
    let show = process::run(
        &[
            "systemctl",
            "show",
            unit,
            "-p",
            "ExecStart",
            "-p",
            "User",
            "-p",
            "LoadState",
        ],
        b"",
        &[],
    )?;
    if !show.contains("LoadState=loaded") {
        return Err(format!("caddy.adopt_unavailable: {unit} is not installed"));
    }
    let u = parse_unit(&show).map_err(|e| format!("caddy.adopt_unavailable: {unit}: {e}"))?;
    let (home, group) = account(&u.user).map_err(|e| format!("caddy.adopt_unavailable: {e}"))?;
    Ok(caddy::Server {
        unit: unit.to_owned(),
        caddyfile: u.config,
        user: u.user,
        group,
        binary: u.binary,
        home,
        adopted: true,
    })
}

/// The storage folder the global options name (`storage file_system <path>` or its `root`), else Caddy's default under
/// the Caddy user's home.
pub fn storage(preamble: &str, home: &str) -> String {
    let mut words = preamble.split_whitespace().peekable();
    while let Some(w) = words.next() {
        if w == "storage" && words.peek() == Some(&"file_system") {
            words.next();
            match words.next() {
                Some("{") => {
                    while let Some(w) = words.next() {
                        if w == "root" {
                            return words
                                .next()
                                .unwrap_or_default()
                                .trim_matches('"')
                                .to_owned();
                        }
                        if w == "}" {
                            break;
                        }
                    }
                }
                Some("root") => {
                    return words
                        .next()
                        .unwrap_or_default()
                        .trim_matches('"')
                        .to_owned();
                }
                Some(path) => return path.trim_matches('"').to_owned(),
                None => {}
            }
        }
    }
    format!("{home}/.local/share/caddy")
}

/// The HTTPS port of the global options, else 443.
pub fn https_port(preamble: &str) -> u16 {
    let words: Vec<&str> = preamble.split_whitespace().collect();
    words
        .windows(2)
        .find(|w| w[0] == "https_port")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(443)
}

/// One certificate file in the storage.
fn certificate(path: &Path) -> Result<Value, String> {
    let out = process::run(
        &[
            "openssl",
            "x509",
            "-noout",
            "-fingerprint",
            "-sha256",
            "-enddate",
            "-issuer",
            "-in",
            &path.to_string_lossy(),
        ],
        b"",
        &[],
    )?;
    let field = |prefix: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix(prefix))
            .map(|v| v.trim().to_owned())
    };
    let domain = path
        .file_stem()
        .map(|s| s.to_string_lossy().replace("wildcard_", "*"))
        .unwrap_or_default();
    Ok(json!({
        "domain": domain,
        "issuer": field("issuer="),
        "not_after": field("notAfter="),
        "sha256": field("sha256 Fingerprint=").map(|f| f.replace(':', "").to_ascii_lowercase()),
        "authority": path.parent().and_then(Path::parent).and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned()),
    }))
}

/// Every `<storage>/certificates/<authority>/<name>/<name>.crt`.
fn certificates(storage: &str) -> Result<Vec<Value>, String> {
    let root = Path::new(storage).join("certificates");
    let mut out = Vec::new();
    let Ok(authorities) = fs::read_dir(&root) else {
        return Ok(out);
    };
    let mut paths = Vec::new();
    for authority in authorities.flatten() {
        for name in fs::read_dir(authority.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let file = name
                .path()
                .join(format!("{}.crt", name.file_name().to_string_lossy()));
            if file.is_file() {
                paths.push(file);
            }
        }
    }
    paths.sort();
    for p in paths {
        out.push(certificate(&p)?);
    }
    Ok(out)
}

/// The SHA-256 fingerprint of the certificate the node serves for `domain` at `127.0.0.1:<port>`, or `None` when the
/// handshake fails (a site that has no certificate yet).
fn served(port: u16, domain: &str) -> Option<String> {
    let address = format!("127.0.0.1:{port}");
    let pem = process::run(
        &[
            "timeout",
            "10",
            "openssl",
            "s_client",
            "-connect",
            &address,
            "-servername",
            domain,
        ],
        b"",
        &[],
    )
    .ok()?;
    let start = pem.find("-----BEGIN CERTIFICATE-----")?;
    let end = pem.find("-----END CERTIFICATE-----")? + "-----END CERTIFICATE-----".len();
    let out = process::run(
        &["openssl", "x509", "-noout", "-fingerprint", "-sha256"],
        &pem.as_bytes()[start..end],
        &[],
    )
    .ok()?;
    out.trim()
        .split_once('=')
        .map(|(_, f)| f.replace(':', "").to_ascii_lowercase())
}

/// The host names the sites serve that a handshake can ask for: no wildcards, no addresses.
fn probe_hosts(sites: &[caddyfile::Site]) -> Vec<String> {
    let mut hosts: Vec<String> = sites
        .iter()
        .flat_map(caddyfile::Site::hosts)
        .filter(|h| !h.contains('*') && h.parse::<std::net::IpAddr>().is_err() && h.contains('.'))
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts
}

fn fingerprints(port: u16, hosts: &[String]) -> BTreeMap<String, Option<String>> {
    hosts.iter().map(|h| (h.clone(), served(port, h))).collect()
}

/// `caddy adapt` of `config` as the Caddy user: the JSON Caddy would run.
fn adapt(server: &caddy::Server, config: &str) -> Result<Value, String> {
    let env = server.env();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = process::run(
        &[
            "runuser",
            "-u",
            &server.user,
            "--",
            &server.binary,
            "adapt",
            "--config",
            config,
            "--adapter",
            "caddyfile",
        ],
        b"",
        &env,
    )
    .map_err(|e| format!("caddy adapt {config}: {e}"))?;
    serde_json::from_str(&out).map_err(|e| format!("caddy adapt {config}: {e}"))
}

/// The site view the Gateway records.
fn site_view(position: usize, site: &caddyfile::Site) -> Value {
    json!({
        "name": site.name(),
        "file": file_name(position, &site.name()),
        "addresses": site.addresses,
        "hosts": site.hosts(),
        "upstreams": site.upstreams(),
        "text": site.text,
    })
}

fn unit_param(params: &Value) -> Result<String, String> {
    match &params["unit"] {
        Value::Null => Ok(DEFAULT_UNIT.to_owned()),
        Value::String(u)
            if u.ends_with(".service")
                && u.len() <= 200
                && u.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"@_.:-".contains(&b)) =>
        {
            Ok(u.clone())
        }
        _ => Err("caddy.input_invalid: params.unit must be a service name".into()),
    }
}

/// The adopted Caddy, or the node's own when it is not adopted yet.
fn current_server(s: &Settings, unit: &str) -> Result<caddy::Server, String> {
    let server = caddy::server(s);
    if server.adopted {
        return Ok(server);
    }
    node_server(unit)
}

/// `caddy.adopt_inspect`: params `{"unit"?}` (default `caddy.service`). Read only.
pub fn inspect(ctx: &Context, params: &Value) -> Result<Value, String> {
    let unit = unit_param(params)?;
    let s = &ctx.roles;
    let adopted = caddy::adopted(s);
    let server = current_server(s, &unit)?;
    let text = fs::read_to_string(&server.caddyfile)
        .map_err(|e| format!("caddy.adopt_unavailable: read {}: {e}", server.caddyfile))?;
    let mut parsed =
        caddyfile::parse(&text).map_err(|e| format!("caddy.adopt_unsupported: {e}"))?;
    if adopted {
        // After adoption the sites live in their own files; read them back as one list.
        parsed.sites = adopted_sites(s)?;
    }
    let storage = storage(&parsed.preamble, &server.home);
    Ok(json!({
        "adopted": adopted,
        "unit": server.unit,
        "caddyfile": server.caddyfile,
        "sha256": sha256_hex(text.as_bytes()),
        "user": server.user,
        "group": server.group,
        "binary": server.binary,
        "storage": storage,
        "https_port": https_port(&parsed.preamble),
        "preamble": parsed.preamble,
        "sites": parsed.sites.iter().enumerate().map(|(i, site)| site_view(i, site)).collect::<Vec<_>>(),
        "certificates": certificates(&storage)?,
    }))
}

/// The adopted site files, parsed back.
fn adopted_sites(s: &Settings) -> Result<Vec<caddyfile::Site>, String> {
    let mut out = Vec::new();
    for name in route::site_files(s)?
        .into_iter()
        .filter(|n| n.starts_with(SITE_PREFIX))
    {
        let text = fs::read_to_string(format!("{}/{name}", sites_folder(s)))
            .map_err(|e| format!("read {name}: {e}"))?;
        out.extend(
            caddyfile::parse(&text)
                .map_err(|e| format!("caddy.adopt_unsupported: {name}: {e}"))?
                .sites,
        );
    }
    Ok(out)
}

/// The Caddyfile adoption leaves: a header, the preamble as it was, and the import of Orbit's sites folder.
pub fn managed_caddyfile(preamble: &str, sites: &str, backup: &str) -> String {
    let mut out = format!(
        "# Adopted by Orbit. Backup: {backup}. Each site is one file in {sites}; the Gateway publishes them.\n"
    );
    out.push_str(preamble);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("\nimport {sites}/*.caddy\n"));
    out
}

/// One site block per entry; anything else (global options, snippets, a second block) is refused, so a publish can only
/// change sites.
fn one_site(text: &str) -> Result<caddyfile::Site, String> {
    let parsed = caddyfile::parse(text).map_err(|e| format!("caddy.input_invalid: {e}"))?;
    let preamble_clean = parsed
        .preamble
        .lines()
        .all(|l| l.trim().is_empty() || l.trim().starts_with('#'));
    match parsed.sites.as_slice() {
        [site] if preamble_clean => Ok(site.clone()),
        _ => Err("caddy.input_invalid: each site text must hold exactly one site block".into()),
    }
}

fn copy_tree(from: &str, to: &str) -> Result<(), String> {
    process::run(&["cp", "-a", "--", from, to], b"", &[])
        .map(|_| ())
        .map_err(|e| format!("caddy.backup_failed: {e}"))
}

fn private_dir(path: &str) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("create {path}: {e}"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())
}

/// Backs up the Caddy configuration folder and the storage into `<lib>/adopted-caddy/backups/<stamp>`.
fn backup(
    s: &Settings,
    server: &caddy::Server,
    storage: &str,
    text: &str,
) -> Result<String, String> {
    let id = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let dir = format!("{}/{id}", backups(s));
    private_dir(&home(s))?;
    private_dir(&backups(s))?;
    if Path::new(&dir).exists() {
        return Err(format!(
            "caddy.backup_failed: backup {id} exists; retry in a second"
        ));
    }
    private_dir(&dir)?;
    let config_dir = Path::new(&server.caddyfile)
        .parent()
        .ok_or("caddy.backup_failed: the Caddyfile has no folder")?
        .to_string_lossy()
        .into_owned();
    copy_tree(&config_dir, &format!("{dir}/config"))?;
    if Path::new(storage).is_dir() {
        copy_tree(storage, &format!("{dir}/storage"))?;
    }
    fs::write(format!("{dir}/Caddyfile"), text).map_err(|e| format!("caddy.backup_failed: {e}"))?;
    let manifest = json!({
        "id": id, "created_at": Utc::now().to_rfc3339(), "caddyfile": server.caddyfile,
        "config": config_dir, "storage": storage, "sha256": sha256_hex(text.as_bytes()), "server": server,
    });
    fs::write(
        format!("{dir}/manifest.json"),
        serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("caddy.backup_failed: {e}"))?;
    Ok(id)
}

/// Publishes `content` as the Caddyfile over the revision `guard` (one validated reload), through `caddy_publish`.
fn publish_caddyfile(server: &caddy::Server, content: &str, guard: &str) -> Result<u32, String> {
    let mut system = orbit_host::NodeSystem::new();
    let blob = system.blob(content.as_bytes().to_vec());
    let folder = Path::new(&server.caddyfile)
        .parent()
        .ok_or("the Caddyfile has no folder")?
        .to_string_lossy()
        .into_owned();
    orbit_host::caddy_publish(
        &system,
        &json!({
            "path": server.caddyfile, "lock": format!("{folder}/.orbit-publish.lock"),
            "content": blob, "guard": {"state": "present", "sha256": guard},
            "owner": {"user": "root", "group": server.group, "mode": "0640"},
            "validator_user": server.user, "binary": server.binary, "home": server.home,
            "unit": server.unit, "replace": "if_different",
        }),
    )
    .map_err(|f| format!("{}: {}", f.code, f.detail))
}

fn write_record(s: &Settings, server: &caddy::Server, state: &Value) -> Result<(), String> {
    private_dir(&home(s))?;
    let record = caddy::adopted_record(s);
    fs::write(
        &record,
        serde_json::to_vec_pretty(server).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("write {record}: {e}"))?;
    fs::write(
        format!("{}/state.json", home(s)),
        serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("write adoption state: {e}"))
}

fn ensure_sites_folder(s: &Settings) -> Result<(), String> {
    for dir in [s.etc(), format!("{}/caddy", s.etc()), sites_folder(s)] {
        if !Path::new(&dir).is_dir() {
            fs::create_dir(&dir).map_err(|e| format!("create {dir}: {e}"))?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// `caddy.adopt`: params `{"sha256", "unit"?}`. `sha256` is the Caddyfile digest `caddy.adopt_inspect` answered; a
/// Caddyfile that changed since is refused (`caddy.adopt_changed`).
pub fn adopt(ctx: &Context, params: &Value) -> Result<Value, String> {
    let unit = unit_param(params)?;
    let expect = params["sha256"]
        .as_str()
        .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("caddy.input_invalid: params.sha256 must be the inspected Caddyfile digest")?;
    let s = &ctx.roles;
    let _guard = route::LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if caddy::adopted(s) {
        return Err("caddy.already_adopted: this node's Caddy is adopted; restore it first".into());
    }
    let server = node_server(&unit)?;
    let text = fs::read_to_string(&server.caddyfile)
        .map_err(|e| format!("caddy.adopt_unavailable: read {}: {e}", server.caddyfile))?;
    if sha256_hex(text.as_bytes()) != expect {
        return Err(
            "caddy.adopt_changed: the Caddyfile changed since it was inspected; inspect again"
                .into(),
        );
    }
    let parsed = caddyfile::parse(&text).map_err(|e| format!("caddy.adopt_unsupported: {e}"))?;
    let mut desired = BTreeMap::new();
    for (position, site) in parsed.sites.iter().enumerate() {
        if desired
            .insert(file_name(position, &site.name()), site.text.clone())
            .is_some()
        {
            return Err(format!(
                "caddy.adopt_unsupported: two sites are named {}; name them apart first",
                site.name()
            ));
        }
    }
    let gid = route::group_id(&server.group)?;
    ensure_sites_folder(s)?;
    let sites = sites_folder(s);
    if !route::site_files(s)?.is_empty() {
        return Err(format!(
            "caddy.adopt_unsupported: {sites} already holds site files; adoption starts from an empty folder"
        ));
    }
    let port = https_port(&parsed.preamble);
    let hosts = probe_hosts(&parsed.sites);
    let before = fingerprints(port, &hosts);
    let storage = storage(&parsed.preamble, &server.home);
    let backup_id = backup(s, &server, &storage, &text)?;
    let managed = managed_caddyfile(&parsed.preamble, &sites, &backup_id);

    // Stage the site files and the candidate Caddyfile; Caddy must adapt them to exactly what it runs now.
    let staged = format!("{}/caddy/.adopt-{}", s.etc(), uuid::Uuid::new_v4().simple());
    let compared = (|| {
        route::make_dir(&staged, gid)?;
        for (name, content) in &desired {
            route::write(&format!("{staged}/{name}"), content.as_bytes(), gid)?;
        }
        let candidate = managed.replace(
            &format!("import {sites}/*.caddy"),
            &format!("import {staged}/*.caddy"),
        );
        let candidate_path = format!("{staged}/Caddyfile");
        route::write(&candidate_path, candidate.as_bytes(), gid)?;
        let old = adapt(&server, &server.caddyfile)?;
        let new = adapt(&server, &candidate_path)?;
        if old != new {
            return Err(
                "caddy.adopt_changes_config: the split configuration would not be the one Caddy runs; nothing changed"
                    .to_string(),
            );
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&staged);
    compared?;

    for (name, content) in &desired {
        route::write(&format!("{sites}/{name}"), content.as_bytes(), gid)?;
    }
    let undo_sites = |s: &Settings| {
        for name in desired.keys() {
            let _ = fs::remove_file(format!("{}/{name}", sites_folder(s)));
        }
    };
    if let Err(e) = publish_caddyfile(&server, &managed, expect) {
        // The live Caddyfile is the old one unless the reload failed after the swap; put the backup back either way.
        let live = fs::read(&server.caddyfile).unwrap_or_default();
        if live != text.as_bytes() {
            let _ = publish_caddyfile(&server, &text, &sha256_hex(&live));
        }
        undo_sites(s);
        return Err(format!(
            "caddy.adopt_failed: {e}; the backup {backup_id} is in place again"
        ));
    }
    let after = fingerprints(port, &hosts);
    let changed: Vec<&String> = hosts
        .iter()
        .filter(|h| before.get(*h) != after.get(*h))
        .collect();
    if !changed.is_empty() {
        let live = fs::read(&server.caddyfile).unwrap_or_default();
        let _ = publish_caddyfile(&server, &text, &sha256_hex(&live));
        undo_sites(s);
        return Err(format!(
            "caddy.certificate_changed: {} served another certificate after the reload; the backup {backup_id} is in place again",
            changed
                .iter()
                .map(|h| h.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let new_sha = sha256_hex(managed.as_bytes());
    write_record(
        s,
        &server,
        &json!({"backup": backup_id, "adopted_at": Utc::now().to_rfc3339(), "caddyfile_sha256": new_sha}),
    )?;
    Ok(json!({
        "backup": backup_id,
        "backup_path": format!("{}/{backup_id}", backups(s)),
        "caddyfile": server.caddyfile,
        "sha256": new_sha,
        "unit": server.unit,
        "sites": parsed.sites.iter().enumerate().map(|(i, site)| site_view(i, site)).collect::<Vec<_>>(),
        "certificates": certificates(&storage)?,
        "served": after,
        "reloaded": true,
    }))
}

/// `caddy.adopted_publish`: params `{"sites": [{"name", "text"}], "mark"?}`. The node serves exactly these adopted
/// sites, validated as a whole and swapped in with one reload. With `mark` (a node name), each site also answers the
/// `Orbit-Ingress: <mark>` header, which the Gateway's public DNS watch looks for.
pub fn publish(ctx: &Context, params: &Value) -> Result<Value, String> {
    let list = params["sites"]
        .as_array()
        .ok_or("caddy.input_invalid: params.sites must be a list")?;
    let mark = match &params["mark"] {
        Value::Null => None,
        Value::String(m)
            if !m.is_empty()
                && m.len() <= 63
                && m.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') =>
        {
            Some(m.clone())
        }
        _ => return Err("caddy.input_invalid: params.mark must be a node name".into()),
    };
    let mut desired = BTreeMap::new();
    for (position, v) in list.iter().enumerate() {
        let name = v["name"]
            .as_str()
            .ok_or("caddy.input_invalid: site.name is required")?;
        let text = v["text"]
            .as_str()
            .ok_or("caddy.input_invalid: site.text is required")?;
        let site = one_site(text)?;
        let text = match &mark {
            Some(m) => caddyfile::insert_first(&site.text, &format!("header {MARK_HEADER} {m}"))
                .map_err(|e| format!("caddy.input_invalid: {e}"))?,
            None => site.text,
        };
        if desired.insert(file_name(position, name), text).is_some() {
            return Err(format!("caddy.input_invalid: site {name} is sent twice"));
        }
    }
    let s = &ctx.roles;
    let _guard = route::LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let gid = route::group_id(&caddy::server(s).group)?;
    route::publish(s, SITE_PREFIX, &desired, gid).map_err(|e| format!("caddy.publish_failed: {e}"))
}

/// `caddy.adopt_restore`: params `{"backup"}`. The backed-up Caddyfile goes back in one validated reload; then Orbit's
/// adopted site files and the adoption record go. Certificates stay in the storage: Caddy only adds to it.
pub fn restore(ctx: &Context, params: &Value) -> Result<Value, String> {
    let id = params["backup"]
        .as_str()
        .filter(|b| !b.is_empty() && b.bytes().all(|c| c.is_ascii_alphanumeric()))
        .ok_or("caddy.input_invalid: params.backup must name a backup")?;
    let s = &ctx.roles;
    let dir = format!("{}/{id}", backups(s));
    let manifest: Value = serde_json::from_slice(
        &fs::read(format!("{dir}/manifest.json"))
            .map_err(|e| format!("caddy.backup_missing: {id}: {e}"))?,
    )
    .map_err(|e| format!("caddy.backup_missing: {id}: {e}"))?;
    let server: caddy::Server = serde_json::from_value(manifest["server"].clone())
        .map_err(|e| format!("caddy.backup_missing: {id}: {e}"))?;
    let text = fs::read_to_string(format!("{dir}/Caddyfile"))
        .map_err(|e| format!("caddy.backup_missing: {id}: {e}"))?;
    if manifest["sha256"].as_str() != Some(sha256_hex(text.as_bytes()).as_str()) {
        return Err(format!(
            "caddy.backup_missing: {id}: the backed-up Caddyfile does not match its digest"
        ));
    }
    let _guard = route::LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let live =
        fs::read(&server.caddyfile).map_err(|e| format!("read {}: {e}", server.caddyfile))?;
    let promoted = publish_caddyfile(&server, &text, &sha256_hex(&live))
        .map_err(|e| format!("caddy.restore_failed: {e}"))?;
    let mut removed = Vec::new();
    for name in route::site_files(s)?
        .into_iter()
        .filter(|n| n.starts_with(SITE_PREFIX))
    {
        fs::remove_file(format!("{}/{name}", sites_folder(s)))
            .map_err(|e| format!("remove {name}: {e}"))?;
        removed.push(name);
    }
    let _ = fs::remove_file(caddy::adopted_record(s));
    let _ = fs::remove_file(format!("{}/state.json", home(s)));
    let mode = fs::metadata(&server.caddyfile)
        .map(|m| m.mode() & 0o777)
        .unwrap_or_default();
    Ok(json!({
        "backup": id, "caddyfile": server.caddyfile, "sha256": manifest["sha256"],
        "changed": promoted == 1, "reloaded": true, "removed": removed, "mode": format!("{mode:o}"),
    }))
}

/// `http.probe`: params `{"probes": [<orbit_host::probe request>, ...]}`. Runs each HTTP probe on the node through
/// `orbit_host::probe` (HEAD activation probes before an ingress relocate switch) and answers `{"probed": [...]}`.
pub fn http_probe(params: &Value) -> Result<Value, String> {
    let probes = params["probes"]
        .as_array()
        .filter(|p| !p.is_empty() && p.len() <= 256)
        .ok_or("http.input_invalid: params.probes must list 1 to 256 probes")?;
    let system = orbit_host::NodeSystem::new();
    let mut probed = Vec::with_capacity(probes.len());
    for probe in probes {
        orbit_host::probe(&system, probe).map_err(|f| {
            let url = probe["url"].as_str().unwrap_or("<url>");
            format!("{}: {} ({url})", f.code, f.detail)
        })?;
        probed.push(probe["url"].clone());
    }
    Ok(json!({"probed": probed}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_unit_from_systemctl_show() {
        let show = "ExecStart={ path=/usr/bin/caddy ; argv[]=/usr/bin/caddy run --environ --config /etc/caddy/Caddyfile ; ignore_errors=no }\nUser=caddy\nLoadState=loaded\n";
        assert_eq!(
            parse_unit(show).unwrap(),
            Unit {
                binary: "/usr/bin/caddy".into(),
                config: "/etc/caddy/Caddyfile".into(),
                user: "caddy".into()
            }
        );
        assert!(
            parse_unit("ExecStart={ path=/usr/bin/caddy ; argv[]=/usr/bin/caddy run ; }\n")
                .is_err()
        );
    }

    #[test]
    fn storage_follows_the_global_options() {
        assert_eq!(
            storage("{\n auto_https disable_certs\n}\n", "/var/lib/caddy"),
            "/var/lib/caddy/.local/share/caddy"
        );
        assert_eq!(
            storage("{\n storage file_system /srv/caddy\n}\n", "/h"),
            "/srv/caddy"
        );
        assert_eq!(
            storage("{\n storage file_system {\n  root /srv/c\n }\n}\n", "/h"),
            "/srv/c"
        );
        assert_eq!(https_port("{\n https_port 8443\n}\n"), 8443);
        assert_eq!(https_port(""), 443);
    }

    #[test]
    fn the_managed_caddyfile_keeps_the_preamble_and_imports_the_sites() {
        let file = managed_caddyfile(
            "{\n    order abort first\n}\n",
            "/etc/orbit-omega/caddy/sites",
            "20261207T100000Z",
        );
        assert!(file.starts_with("# Adopted by Orbit. Backup: 20261207T100000Z."));
        assert!(file.contains("{\n    order abort first\n}\n"));
        assert!(file.ends_with("\nimport /etc/orbit-omega/caddy/sites/*.caddy\n"));
    }

    #[test]
    fn site_files_are_named_by_the_site() {
        assert_eq!(file_name(0, "route-389"), "adopted-000-route-389.caddy");
        assert_eq!(file_name(12, "*.Old.test"), "adopted-012-_.old.test.caddy");
        // The folder is read in name order, which is the Caddyfile's order.
        let mut names = vec![file_name(10, "a"), file_name(2, "z"), file_name(0, "m")];
        names.sort();
        assert_eq!(
            names,
            [
                "adopted-000-m.caddy",
                "adopted-002-z.caddy",
                "adopted-010-a.caddy"
            ]
        );
    }

    #[test]
    fn a_published_site_text_holds_one_site_and_nothing_else() {
        assert!(one_site("# orbit: ingress route-1\na.orbit {\n respond 200\n}\n").is_ok());
        for bad in [
            "{\n admin off\n}\na.orbit {\n respond 200\n}\n",
            "a.orbit {\n respond 200\n}\nb.orbit {\n respond 200\n}\n",
            "(snip) {\n respond 200\n}\n",
            "import /etc/passwd\n",
        ] {
            assert!(one_site(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn probes_only_names_a_handshake_can_ask_for() {
        let c = caddyfile::parse("a.example, *.b.example {\n respond 200\n}\n10.0.0.1 {\n respond 200\n}\n:8080 {\n respond 1\n}\n").unwrap();
        assert_eq!(probe_hosts(&c.sites), ["a.example"]);
    }
}
