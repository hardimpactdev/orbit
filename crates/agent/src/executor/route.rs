//! `route.caddy_converge`: the node's Caddy serves exactly the Routes the Gateway sent.
//!
//! As Orbit's Caddy build does: render, write a candidate beside the live configuration,
//! `caddy validate` it as the Caddy user, then swap it in and reload. Each Route is one file,
//! `sites/route-<domain>.caddy`; other files in `sites/` (such as the websocket registry site)
//! are kept and validated with the candidate. A failed validation leaves the live files as they
//! were.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;

use serde_json::{Value, json};

use super::{Context, process, roles::caddy};

/// One converge at a time, as Orbit's Caddy publication lock.
static LOCK: Mutex<()> = Mutex::new(());

const ROUTE_FILE_PREFIX: &str = "route-";

/// One Route's site, as the Gateway sends it.
#[derive(Debug, Clone, PartialEq)]
pub struct Site {
    pub id: i64,
    pub domain: String,
    pub public: bool,
    pub upstream: String,
}

fn parse(params: &Value) -> Result<Vec<Site>, String> {
    let sites = params["sites"]
        .as_array()
        .ok_or("params.sites must be a list")?;
    sites
        .iter()
        .map(|v| {
            let domain = v["domain"].as_str().ok_or("site.domain is required")?;
            let upstream = v["upstream"].as_str().ok_or("site.upstream is required")?;
            let public = match v["publication"].as_str() {
                Some("private") => false,
                Some("public") => true,
                _ => return Err("site.publication must be private or public".to_string()),
            };
            // The Gateway validated both; the agent still refuses anything Caddy would read as
            // more than one token.
            let token = |s: &str| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-:/*[]_".contains(&b))
            };
            if !token(domain) || !token(upstream) {
                return Err(format!("site {domain:?} has an invalid domain or upstream"));
            }
            Ok(Site {
                id: v["id"].as_i64().ok_or("site.id is required")?,
                domain: domain.into(),
                public,
                upstream: upstream.into(),
            })
        })
        .collect()
}

/// `route-<domain>.caddy`; a wildcard's `*` becomes `_wildcard_`.
pub fn file_name(domain: &str) -> String {
    format!(
        "{ROUTE_FILE_PREFIX}{}.caddy",
        domain.replace('*', "_wildcard_")
    )
}

/// A custom proxy site, as Orbit's Rust Gateway renders one (`route_publication/caddy/routes.rs`:
/// `ordinary` and `service_proxy`). A private Route gets a certificate from Caddy's internal
/// authority (Orbit uses its own); a public one listens on the bare domain with
/// `tls force_automate`. The proxy streams (`flush_interval -1`) and allows long requests.
pub fn render(site: &Site) -> String {
    let (address, tls) = if site.public {
        (site.domain.clone(), "tls force_automate")
    } else {
        (format!("https://{}", site.domain), "tls internal")
    };
    format!(
        "# Managed by Orbit: route {id}. route.caddy_converge rewrites this file.\n\
         {address} {{\n    {tls}\n    reverse_proxy {upstream} {{\n        flush_interval -1\n        \
         transport http {{\n            read_timeout 1h\n            response_header_timeout 1h\n        }}\n    }}\n}}\n",
        id = site.id,
        upstream = site.upstream,
    )
}

/// The candidate Caddyfile: the live one with its sites import pointing at `staged`.
pub fn candidate(live: &str, sites: &str, staged: &str) -> Result<String, String> {
    let import = format!("import {sites}/*.caddy");
    if !live.contains(&import) {
        return Err(format!("the Caddyfile does not import {sites}/*.caddy"));
    }
    Ok(live.replace(&import, &format!("import {staged}/*.caddy")))
}

pub fn converge(ctx: &Context, params: &Value) -> Result<Value, String> {
    let sites = parse(params)?;
    let s = &ctx.roles;
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let conf = format!("{}/caddy", s.etc());
    let live_sites = format!("{conf}/sites");
    let caddyfile = format!("{conf}/Caddyfile");
    let group = caddy::user(s);
    let gid = group_id(&group)?;

    let mut desired = BTreeMap::new();
    for site in &sites {
        if desired
            .insert(file_name(&site.domain), render(site))
            .is_some()
        {
            return Err(format!("domain {} is sent twice", site.domain));
        }
    }
    let existing = list_caddy_files(&live_sites)?;

    // Stage every site the new configuration has, then validate it as the Caddy user.
    let staged = format!("{conf}/.staged-{}", uuid::Uuid::new_v4());
    let result = (|| {
        make_dir(&staged, gid)?;
        for name in existing
            .iter()
            .filter(|n| !n.starts_with(ROUTE_FILE_PREFIX))
        {
            let content = fs::read(format!("{live_sites}/{name}"))
                .map_err(|e| format!("read {name}: {e}"))?;
            write(&format!("{staged}/{name}"), &content, gid)?;
        }
        for (name, content) in &desired {
            write(&format!("{staged}/{name}"), content.as_bytes(), gid)?;
        }
        let live = fs::read_to_string(&caddyfile).map_err(|e| format!("read Caddyfile: {e}"))?;
        let candidate_path = format!("{staged}/Caddyfile");
        write(
            &candidate_path,
            candidate(&live, &live_sites, &staged)?.as_bytes(),
            gid,
        )?;
        validate(s, &group, &candidate_path)
    })();
    let _ = fs::remove_dir_all(&staged);
    result?;

    // Swap: write the changed Route files, drop the Routes that went.
    let mut changed = Vec::new();
    for (name, content) in &desired {
        let path = format!("{live_sites}/{name}");
        if fs::read(&path).is_ok_and(|old| old == content.as_bytes()) {
            continue;
        }
        let tmp = format!("{live_sites}/.{name}.new");
        write(&tmp, content.as_bytes(), gid)?;
        fs::rename(&tmp, &path).map_err(|e| format!("publish {name}: {e}"))?;
        changed.push(name.clone());
    }
    let mut removed = Vec::new();
    for name in existing
        .iter()
        .filter(|n| n.starts_with(ROUTE_FILE_PREFIX) && !desired.contains_key(*n))
    {
        fs::remove_file(format!("{live_sites}/{name}"))
            .map_err(|e| format!("remove {name}: {e}"))?;
        removed.push(name.clone());
    }
    let reloaded = !(changed.is_empty() && removed.is_empty());
    if reloaded {
        process::run(&["systemctl", "reload", &caddy::unit(s)], b"", &[])?;
    }
    Ok(json!({
        "sites": desired.keys().collect::<Vec<_>>(),
        "changed": changed,
        "removed": removed,
        "reloaded": reloaded,
    }))
}

fn validate(s: &super::roles::Settings, user: &str, config: &str) -> Result<(), String> {
    let data = format!("{}/caddy", s.lib());
    let bin = caddy::binary(s);
    process::run(
        &[
            "runuser",
            "-u",
            user,
            "--",
            &bin,
            "validate",
            "--config",
            config,
            "--adapter",
            "caddyfile",
        ],
        b"",
        &[("XDG_CONFIG_HOME", &data), ("XDG_DATA_HOME", &data)],
    )
    .map(|_| ())
    .map_err(|e| format!("caddy validate: {e}"))
}

fn list_caddy_files(dir: &str) -> Result<Vec<String>, String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map_err(|e| format!("read {dir}: {e}"))?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.ends_with(".caddy") && !n.starts_with('.'))
        .collect();
    names.sort();
    Ok(names)
}

fn group_id(name: &str) -> Result<u32, String> {
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: getgrnam reads a NUL-terminated name and returns a pointer into static storage
    // or null; the gid is copied out before any other call.
    let gr = unsafe { libc::getgrnam(c.as_ptr()) };
    if gr.is_null() {
        return Err(format!("no group {name}: is Caddy installed?"));
    }
    Ok(unsafe { (*gr).gr_gid })
}

fn make_dir(path: &str, gid: u32) -> Result<(), String> {
    fs::create_dir(path).map_err(|e| format!("create {path}: {e}"))?;
    std::os::unix::fs::chown(path, Some(0), Some(gid)).map_err(|e| e.to_string())?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o750)).map_err(|e| e.to_string())
}

/// A root-owned file the Caddy group reads (0640).
fn write(path: &str, content: &[u8], gid: u32) -> Result<(), String> {
    use std::io::Write;
    let _ = fs::remove_file(path);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
        .open(path)
        .map_err(|e| format!("write {path}: {e}"))?;
    f.write_all(content)
        .map_err(|e| format!("write {path}: {e}"))?;
    std::os::unix::fs::chown(Path::new(path), Some(0), Some(gid)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sites_render_one_proxy_each() {
        let site = Site {
            id: 3,
            domain: "docs.orbit".into(),
            public: false,
            upstream: "http://127.0.0.1:9000".into(),
        };
        assert_eq!(
            render(&site),
            "# Managed by Orbit: route 3. route.caddy_converge rewrites this file.\n\
             https://docs.orbit {\n    tls internal\n    reverse_proxy http://127.0.0.1:9000 {\n        \
             flush_interval -1\n        transport http {\n            read_timeout 1h\n            \
             response_header_timeout 1h\n        }\n    }\n}\n"
        );
        let public = render(&Site {
            public: true,
            ..site
        });
        assert!(public.contains("\ndocs.orbit {\n    tls force_automate\n"));
        assert_eq!(file_name("docs.orbit"), "route-docs.orbit.caddy");
        assert_eq!(file_name("*.a.orbit"), "route-_wildcard_.a.orbit.caddy");
    }

    #[test]
    fn params_are_checked() {
        let ok = json!({"sites": [{"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "http://127.0.0.1:1"}]});
        assert_eq!(parse(&ok).unwrap()[0].domain, "a.orbit");
        assert_eq!(parse(&json!({"sites": []})).unwrap(), vec![]);
        for bad in [
            json!({}),
            json!({"sites": [{"id": 1, "domain": "a.orbit", "publication": "open", "upstream": "http://x"}]}),
            json!({"sites": [{"id": 1, "domain": "a.orbit {", "publication": "private", "upstream": "http://x"}]}),
            json!({"sites": [{"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "http://x\nrespond 1"}]}),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_candidate_imports_the_staged_sites() {
        let live = "{\n\tadmin off\n}\n\nimport /etc/orbit/caddy/sites/*.caddy\n";
        assert_eq!(
            candidate(live, "/etc/orbit/caddy/sites", "/etc/orbit/caddy/.staged-1").unwrap(),
            "{\n\tadmin off\n}\n\nimport /etc/orbit/caddy/.staged-1/*.caddy\n"
        );
        assert!(candidate("{}", "/etc/orbit/caddy/sites", "/x").is_err());
    }
}
