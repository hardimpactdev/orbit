//! `route.caddy_converge`: the node's Caddy serves exactly the Routes the Gateway sent.
//!
//! Renders each Route as `sites/route-<domain>.caddy` and publishes the set through
//! [`orbit_host::caddy_sites_publish_locked`] under Orbit's root-owned Caddy publication lock
//! (`/run/lock/<prefix>/caddy.lock`): stages a candidate beside the live configuration, runs `caddy validate` as the
//! Caddy user, verifies the revision guard before and after validation, swaps changed files atomically, reloads Caddy,
//! and verifies the installed files after reload. Other files in `sites/` (such as the websocket registry site) are
//! kept and validated with the candidate. A failed validation or stale revision leaves the live files untouched.
//!
//! A development Instance's Route may carry a wake handler (`site.wake`), as Orbit's Gateway renders it
//! (`route_publication/caddy/routes.rs`: `container_wake`): while the Instance's asleep marker exists, a visit first
//! goes to the Gateway's activation endpoint (`forward_auth`), which wakes the Instance and answers once it runs; then
//! the proxy serves the visit. Every other visit is written to the Instance's access log, which dates its last visit.
//!
//! A production Instance's Route (`site.release`, the Instance's id) imports the Instance's own `upstream.caddy`
//! (`/var/lib/<prefix>/production/<id>/upstream.caddy`) instead of naming an upstream: the release switch owns that file
//! and rewrites it under the routing lock, and this render only adds the `import` line (Orbit's production Route). Until
//! the Instance's create writes that file the site is skipped and named in the answer's `skipped`; the node's other sites
//! are served all the same.
//!
//! Behind a Cluster Router (`cluster.rs`) a Route's site carries a Gateway-signed certificate (`"tls": "orbit"`), so the
//! Router can check it with the Orbit root, and its Router's addresses (`router_sources`): the site then answers only
//! the Router and sends every other visitor a 421. Both go away when the Gateway sends the site without them
//! (`cluster:router:unset`).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use orbit_host::{CaddyReload, FileLock, NodeSystem};
use serde_json::{Value, json};

use super::{Context, process, roles::caddy, tls};

/// Holds Orbit's root-owned Caddy publication lock (`/run/lock/<prefix>/caddy.lock`), a 0600 file in a 0700
/// root-owned directory, until the guard drops. Every writer of Caddy configuration, certificates, or reloads
/// (Routes, Cluster Router, websocket registry/listener, role install/converge/remove, adoption, production release
/// switches, and TLS) shares this lock.
pub(super) fn lock(s: &super::roles::Settings) -> Result<FileLock, String> {
    caddy::lock(s)
}

const ROUTE_FILE_PREFIX: &str = "route-";

/// One Route's site, as the Gateway sends it.
#[derive(Debug, Clone, PartialEq)]
pub struct Site {
    pub id: i64,
    pub domain: String,
    pub public: bool,
    pub upstream: Upstream,
    /// Optional dev-server upstream (`http://<container>:5173`) for `/__orbit/vite` and
    /// `/__orbit/vite/*` (Orbit's `with_development_server`).
    pub vite_upstream: Option<String>,
    /// The wake handler of a development Instance's Route.
    pub wake: Option<Wake>,
    /// Serve the Gateway-signed certificate of the domain (`"tls": "orbit"`), not one from Caddy's internal authority.
    pub orbit_certificate: bool,
    /// The Cluster Router's addresses. When set, only they reach the site; everyone else gets a 421.
    pub router_sources: Vec<String>,
}

/// Where the site sends its visits.
#[derive(Debug, Clone, PartialEq)]
pub enum Upstream {
    /// A proxy to this URL.
    Url(String),
    /// The production Instance's `upstream.caddy`, which its release switch writes.
    Release(u64),
}

/// The folder of the production Instances' release files on the node.
pub fn production(s: &super::roles::Settings) -> String {
    format!("{}/production", s.lib())
}

/// The file a production Instance's site imports.
pub fn upstream_file(production: &str, instance_id: u64) -> String {
    format!("{production}/{instance_id}/upstream.caddy")
}

/// Where a visit to a sleeping Instance goes first.
#[derive(Debug, Clone, PartialEq)]
pub struct Wake {
    pub instance_id: u64,
    /// The Gateway's origin, such as `http://10.0.0.1:8080`.
    pub origin: String,
    /// The `Host` the Gateway expects, when it is not the origin's.
    pub host: Option<String>,
}

/// A value Caddy reads as one token.
fn token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:/*[]_".contains(&b))
}

fn parse_wake(v: &Value) -> Result<Option<Wake>, String> {
    if v.is_null() {
        return Ok(None);
    }
    let instance_id = v["instance_id"]
        .as_u64()
        .filter(|id| *id > 0)
        .ok_or("site.wake.instance_id must be a positive integer")?;
    let origin = v["activation_origin"]
        .as_str()
        .filter(|o| (o.starts_with("http://") || o.starts_with("https://")) && token(o))
        .ok_or("site.wake.activation_origin must be an http or https origin")?;
    let host = match &v["activation_host"] {
        Value::Null => None,
        Value::String(h) if token(h) && !h.contains('/') => Some(h.clone()),
        _ => return Err("site.wake.activation_host must be a host name".into()),
    };
    Ok(Some(Wake {
        instance_id,
        origin: origin.into(),
        host,
    }))
}

fn parse(params: &Value) -> Result<Vec<Site>, String> {
    let sites = params["sites"]
        .as_array()
        .ok_or("params.sites must be a list")?;
    sites
        .iter()
        .map(|v| {
            let domain = v["domain"].as_str().ok_or("site.domain is required")?;
            let upstream = match (&v["upstream"], &v["release"]) {
                (Value::String(u), Value::Null) => Upstream::Url(u.clone()),
                (Value::Null, r) if r.as_u64().is_some_and(|id| id > 0) => {
                    Upstream::Release(r.as_u64().unwrap_or_default())
                }
                _ => {
                    return Err(
                        "site needs either upstream or release, a positive Instance id".into(),
                    );
                }
            };
            let public = match v["publication"].as_str() {
                Some("private") => false,
                Some("public") => true,
                _ => return Err("site.publication must be private or public".to_string()),
            };
            // The Gateway validated both; the agent still refuses anything Caddy would read as
            // more than one token.
            if !token(domain) || matches!(&upstream, Upstream::Url(u) if !token(u)) {
                return Err(format!("site {domain:?} has an invalid domain or upstream"));
            }
            let orbit_certificate = match v["tls"].as_str() {
                None if v["tls"].is_null() => false,
                Some("internal") => false,
                Some("orbit") if !public => true,
                _ => {
                    return Err(
                        "site.tls must be internal or orbit, and orbit only on a private Route"
                            .into(),
                    );
                }
            };
            if orbit_certificate && !tls::valid_domain(domain) {
                return Err(format!("site {domain:?} cannot hold an Orbit certificate"));
            }
            let router_sources = match &v["router_sources"] {
                Value::Null => Vec::new(),
                other => tls::sources(other, 1).map_err(|e| format!("site.router_sources: {e}"))?,
            };
            if !router_sources.is_empty() && !orbit_certificate {
                return Err("site.router_sources needs \"tls\": \"orbit\"".into());
            }
            let vite_upstream = match &v["vite_upstream"] {
                Value::Null => None,
                Value::String(u)
                    if (u.starts_with("http://") || u.starts_with("https://")) && token(u) =>
                {
                    Some(u.clone())
                }
                _ => {
                    return Err("site.vite_upstream must be an http or https upstream".into());
                }
            };
            if vite_upstream.is_some() && matches!(upstream, Upstream::Release(_)) {
                return Err(
                    "site.vite_upstream: a production Route has no development server".into(),
                );
            }
            let wake = parse_wake(&v["wake"])?;
            if wake.is_some() && matches!(upstream, Upstream::Release(_)) {
                return Err("site.wake: a production Route has no wake handler yet".into());
            }
            Ok(Site {
                id: v["id"].as_i64().ok_or("site.id is required")?,
                domain: domain.into(),
                public,
                upstream,
                vite_upstream,
                wake,
                orbit_certificate,
                router_sources,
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
/// `hibernation` is the folder of the asleep markers and access logs.
/// `certificates` is the folder of the Gateway-signed pairs ([`tls::certificates`]).
/// `production` is the folder of the production Instances' release files ([`production`]).
#[cfg(test)]
pub fn render(site: &Site, hibernation: &str, certificates: &str, production: &str) -> String {
    render_for(site, hibernation, certificates, production, false)
}

/// Renders one site file. When `local_http` is true (Caddy serves a non-80 `http_port` behind a
/// front Caddy on the same host), a private site without an Orbit Router certificate also gets a
/// loopback-only `http://<domain>` block so the front Caddy can terminate TLS and forward over
/// `127.0.0.1:<http_port>` without triggering an HTTP->HTTPS redirect loop.
pub fn render_for(
    site: &Site,
    hibernation: &str,
    certificates: &str,
    production: &str,
    local_http: bool,
) -> String {
    let (address, tls) = if site.public {
        (site.domain.clone(), "tls force_automate".to_string())
    } else if site.orbit_certificate {
        (
            format!("https://{}", site.domain),
            tls::directive(certificates, &site.domain),
        )
    } else {
        (
            format!("https://{}", site.domain),
            "tls internal".to_string(),
        )
    };
    let application = match &site.upstream {
        Upstream::Url(url) => proxy(url),
        // Slice 6 (ADR 0265) adds the production wake handler around this import.
        Upstream::Release(id) => format!("import {}", upstream_file(production, *id)),
    };
    let routed = match &site.vite_upstream {
        None => application,
        Some(vite) => with_development_server(&application, vite),
    };
    let mut handlers = match &site.wake {
        None => routed,
        Some(wake) => container_wake(wake, hibernation, &routed),
    };
    if !site.router_sources.is_empty() {
        // `handle` runs before `route` and the proxy, so a visitor that is not the Router never reaches them.
        handlers = format!(
            "@orbit_direct not remote_ip {sources}\n    handle @orbit_direct {{\n        \
             respond \"Orbit Route served by the Cluster Router\" 421\n    }}\n    {handlers}",
            sources = site.router_sources.join(" "),
        );
    }
    let mut out = format!(
        "# Managed by Orbit: route {id}. route.caddy_converge rewrites this file.\n\
         {address} {{\n    {tls}\n    {handlers}\n}}\n",
        id = site.id,
    );
    if local_http && !site.public && !site.orbit_certificate {
        out.push_str(&format!(
            "\nhttp://{domain} {{\n    @orbit_not_local not remote_ip 127.0.0.1 ::1\n    \
             handle @orbit_not_local {{\n        redir https://{{host}}{{uri}} permanent\n    }}\n    \
             {handlers}\n}}\n",
            domain = site.domain,
        ));
    }
    out
}

/// The streaming proxy to `upstream` every site uses, and a production release's `upstream.caddy` holds. Upstreams are
/// the node's own containers and ports or fleet addresses, never the internet, so the request never takes the egress
/// proxy a node's environment may name (`network_proxy none`; Caddy otherwise follows `HTTP_PROXY`).
pub fn proxy(upstream: &str) -> String {
    format!(
        "reverse_proxy {upstream} {{\n        flush_interval -1\n        \
         transport http {{\n            read_timeout 1h\n            response_header_timeout 1h\n            \
         network_proxy none\n        }}\n    }}"
    )
}

/// Routes `/__orbit/vite` and `/__orbit/vite/*` to the Instance's dev server and every other
/// request to `application` (ported from Orbit's `route_publication/caddy/routes.rs`:
/// `with_development_server`).
fn with_development_server(application: &str, vite_upstream: &str) -> String {
    let vite = proxy(vite_upstream).replace('\n', "\n    ");
    let app = application.replace('\n', "\n    ");
    format!(
        "@orbit_vite {{\n        path /__orbit/vite /__orbit/vite/*\n    }}\n    \
         handle @orbit_vite {{\n        {vite}\n    }}\n    \
         handle {{\n        {app}\n    }}"
    )
}

/// The wake handler around `proxy` (Orbit's `container_wake` and `activation`). Probes (`X-Orbit-Probe: 1`) and visits
/// that find the Instance asleep are not logged; every other visit is, in a log Caddy keeps to 1 MiB.
fn container_wake(wake: &Wake, hibernation: &str, proxy: &str) -> String {
    let id = wake.instance_id;
    let host = wake
        .host
        .as_ref()
        .map(|h| format!("\n            header_up Host {h}"))
        .unwrap_or_default();
    format!(
        r#"@orbit_probe header X-Orbit-Probe 1
    log_skip @orbit_probe
    log_skip @orbit_asleep
    log {{
        output file {hibernation}/app-instance-{id}.log {{
            roll_size 1MiB
            roll_keep 1
        }}
    }}
    @orbit_asleep {{
        not header X-Orbit-Probe 1
        file {{
            root {hibernation}
            try_files /app-instance-{id}.asleep
        }}
    }}
    route {{
        forward_auth @orbit_asleep {origin} {{
            uri {path}/{id}{host}
        }}
        {proxy}
    }}"#,
        origin = wake.origin,
        path = orbit_power::ACTIVATION_PATH,
        proxy = proxy.replace("\n", "\n    "),
    )
}

fn parse_guard(v: &Value) -> Result<Option<String>, String> {
    if v.is_null() {
        return Ok(None);
    }
    let sha = v["sha256"]
        .as_str()
        .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("route.input_invalid: params.guard.sha256 must be a 64-character hex digest")?;
    Ok(Some(sha.to_ascii_lowercase()))
}

pub fn converge(ctx: &Context, params: &Value) -> Result<Value, String> {
    let certificates = tls::parse_certificates(&params["certificates"])?;
    let guard = parse_guard(&params["guard"])?;
    let effective = ctx.roles.effective();
    let s = &effective;
    let hibernation = caddy::hibernation(s);
    let folder = tls::certificates(s);
    let production = production(s);
    let (sites, skipped) = ready(parse(params)?, &production);
    let local_http = s.http_port != 80;
    let mut desired = BTreeMap::new();
    for site in &sites {
        if desired
            .insert(
                file_name(&site.domain),
                render_for(site, &hibernation, &folder, &production, local_http),
            )
            .is_some()
        {
            return Err(format!("domain {} is sent twice", site.domain));
        }
    }
    let lock = lock(s)?;
    let gid = group_id(&caddy::server(s).group)?;
    let installed = tls::install(s, &certificates, gid, &lock)?;
    // Caddy reads certificate files when it loads its configuration.
    let reload = if installed.is_empty() {
        CaddyReload::IfChanged
    } else {
        CaddyReload::Always
    };
    let mut out = publish_sites(
        s,
        ROUTE_FILE_PREFIX,
        &desired,
        guard.as_deref(),
        reload,
        &lock,
    )?;
    out["certificates_changed"] = json!(installed);
    out["skipped"] = json!(skipped);
    Ok(out)
}

/// Splits off the sites the node cannot serve yet: a production Route whose Instance has no `upstream.caddy`. Answers
/// the rest and the skipped Routes' ids, so one Instance that is not ready leaves every other site served.
fn ready(sites: Vec<Site>, production: &str) -> (Vec<Site>, Vec<i64>) {
    let (ready, waiting): (Vec<_>, Vec<_>) =
        sites.into_iter().partition(|site| match site.upstream {
            Upstream::Release(id) => Path::new(&upstream_file(production, id)).is_file(),
            Upstream::Url(_) => true,
        });
    (ready, waiting.into_iter().map(|site| site.id).collect())
}

/// Makes the node's Caddy serve exactly `desired` among the site files that start with `prefix`, through
/// `orbit_host::caddy_sites_publish_locked` under the caller's held Caddy publication lock.
pub(super) fn publish(
    s: &super::roles::Settings,
    prefix: &str,
    desired: &BTreeMap<String, String>,
    lock: &FileLock,
) -> Result<Value, String> {
    publish_sites(s, prefix, desired, None, CaddyReload::IfChanged, lock)
}

/// Like [`publish`], with an optional expected revision guard and explicit reload mode.
pub(super) fn publish_sites(
    s: &super::roles::Settings,
    prefix: &str,
    desired: &BTreeMap<String, String>,
    guard: Option<&str>,
    reload: CaddyReload,
    lock: &FileLock,
) -> Result<Value, String> {
    let mut system = NodeSystem::new();
    let server = caddy::server(s);
    let sites_dir = format!("{}/caddy/sites", s.etc());
    publish_sites_with(
        &mut system,
        &server,
        &sites_dir,
        &caddy::lock_path(s),
        prefix,
        desired,
        guard,
        reload,
        lock,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Internal publication helper parameterized for scratch-root tests"
)]
pub(crate) fn publish_sites_with<S: caddy::PublishSystem>(
    system: &mut S,
    server: &caddy::Server,
    sites_dir: &str,
    lock_path: &str,
    prefix: &str,
    desired: &BTreeMap<String, String>,
    guard: Option<&str>,
    reload: CaddyReload,
    lock: &FileLock,
) -> Result<Value, String> {
    let mut blobs = serde_json::Map::new();
    for (name, content) in desired {
        blobs.insert(name.clone(), system.put_blob(content.as_bytes().to_vec()));
    }
    let guard_json = match guard {
        Some(sha256) => json!({"state": "revision", "sha256": sha256}),
        None => json!({"state": "current"}),
    };
    let out = orbit_host::caddy_sites_publish_locked(
        system,
        &json!({
            "caddyfile": server.caddyfile,
            "sites_dir": sites_dir,
            "lock": lock_path,
            "prefixes": [prefix],
            "desired": Value::Object(blobs),
            "guard": guard_json,
            "owner": {"user": "root", "group": server.group, "mode": "0640"},
            "validator_user": server.user,
            "binary": server.binary,
            "home": server.home,
            "env": server.env_entries(),
            "unit": server.unit,
            "reload": reload.as_str(),
        }),
        lock,
    )
    .map_err(|f| format!("{}: {}", f.code, f.detail))?;
    Ok(json!({
        "sites": out.sites,
        "changed": out.changed,
        "removed": out.removed,
        "reloaded": out.reloaded,
        "revision": out.revision,
    }))
}

/// Reloads the node's Caddy while the caller holds the Caddy publication lock. Its `ExecReload` forces the reload, so
/// certificate or upstream files that changed under an unchanged configuration are read again.
pub(super) fn reload(s: &super::roles::Settings, lock: &FileLock) -> Result<(), String> {
    let system = NodeSystem::new();
    orbit_host::caddy_reload_locked(
        &system,
        &caddy::server(s).unit,
        &caddy::lock_path(s),
        CaddyReload::Always,
        lock,
    )
    .map(|_| ())
    .map_err(|f| format!("{}: {}", f.code, f.detail))
}

/// Every site file name in the node's sites folder.
pub(super) fn site_files(s: &super::roles::Settings) -> Result<Vec<String>, String> {
    list_caddy_files(&format!("{}/caddy/sites", s.etc()))
}

/// Validates the node's live Caddy configuration as the Caddy user.
pub(super) fn validate_live(s: &super::roles::Settings) -> Result<(), String> {
    let server = caddy::server(s);
    validate(&server, &server.caddyfile)
}

/// `caddy validate` of `config` as the Caddy user, with the Caddy user's folders.
pub(super) fn validate(server: &caddy::Server, config: &str) -> Result<(), String> {
    let env = server.env();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    process::run(
        &[
            "runuser",
            "-u",
            &server.user,
            "--",
            &server.binary,
            "validate",
            "--config",
            config,
            "--adapter",
            "caddyfile",
        ],
        b"",
        &env,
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

pub(super) fn group_id(name: &str) -> Result<u32, String> {
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: getgrnam reads a NUL-terminated name and returns a pointer into static storage
    // or null; the gid is copied out before any other call.
    let gr = unsafe { libc::getgrnam(c.as_ptr()) };
    if gr.is_null() {
        return Err(format!("no group {name}: is Caddy installed?"));
    }
    Ok(unsafe { (*gr).gr_gid })
}

pub(super) fn make_dir(path: &str, gid: u32) -> Result<(), String> {
    fs::create_dir(path).map_err(|e| format!("create {path}: {e}"))?;
    std::os::unix::fs::chown(path, Some(0), Some(gid)).map_err(|e| e.to_string())?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o750)).map_err(|e| e.to_string())
}

/// A root-owned file the Caddy group reads (0640).
pub(super) fn write(path: &str, content: &[u8], gid: u32) -> Result<(), String> {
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

    const CERTS: &str = "/etc/orbit/caddy/certificates";
    const PROD: &str = "/var/lib/orbit/production";

    #[test]
    fn a_production_route_imports_its_instances_upstream_file_with_the_route_tls() {
        let params = json!({"sites": [{"id": 9, "domain": "shop.orbit", "publication": "private", "release": 12}]});
        let site = parse(&params).unwrap().remove(0);
        assert_eq!(site.upstream, Upstream::Release(12));
        assert_eq!(
            render(&site, "/var/lib/orbit/caddy/hibernation", CERTS, PROD),
            "# Managed by Orbit: route 9. route.caddy_converge rewrites this file.\n\
             https://shop.orbit {\n    tls internal\n    import /var/lib/orbit/production/12/upstream.caddy\n}\n"
        );
        let public = json!({"sites": [{"id": 9, "domain": "shop.example", "publication": "public", "release": 12}]});
        let text = render(&parse(&public).unwrap()[0], "/h", CERTS, PROD);
        assert!(
            text.contains("\nshop.example {\n    tls force_automate\n    import "),
            "{text}"
        );
        for bad in [
            json!({"id": 9, "domain": "a.orbit", "publication": "private", "release": 0}),
            json!({"id": 9, "domain": "a.orbit", "publication": "private", "release": 3, "upstream": "http://x"}),
            json!({"id": 9, "domain": "a.orbit", "publication": "private"}),
            json!({"id": 9, "domain": "a.orbit", "publication": "private", "release": 3,
                "wake": {"instance_id": 3, "activation_origin": "http://x"}}),
        ] {
            assert!(parse(&json!({"sites": [bad]})).is_err(), "{bad}");
        }
    }

    #[test]
    fn sites_render_one_proxy_each() {
        let site = Site {
            id: 3,
            domain: "docs.orbit".into(),
            public: false,
            upstream: Upstream::Url("http://127.0.0.1:9000".into()),
            vite_upstream: None,
            wake: None,
            orbit_certificate: false,
            router_sources: Vec::new(),
        };
        assert_eq!(
            render(&site, "/var/lib/orbit/caddy/hibernation", CERTS, PROD),
            "# Managed by Orbit: route 3. route.caddy_converge rewrites this file.\n\
             https://docs.orbit {\n    tls internal\n    reverse_proxy http://127.0.0.1:9000 {\n        \
             flush_interval -1\n        transport http {\n            read_timeout 1h\n            \
             response_header_timeout 1h\n            network_proxy none\n        }\n    }\n}\n"
        );
        let public = render(
            &Site {
                public: true,
                ..site
            },
            "/var/lib/orbit/caddy/hibernation",
            CERTS,
            PROD,
        );
        assert!(public.contains("\ndocs.orbit {\n    tls force_automate\n"));
        assert_eq!(file_name("docs.orbit"), "route-docs.orbit.caddy");
        assert_eq!(file_name("*.a.orbit"), "route-_wildcard_.a.orbit.caddy");
    }

    #[test]
    fn a_wake_route_sends_marked_visits_to_the_gateway_first() {
        let site = Site {
            id: 4,
            domain: "shop.orbit".into(),
            public: false,
            upstream: Upstream::Url("http://10.0.3.7:8080".into()),
            vite_upstream: None,
            wake: Some(Wake {
                instance_id: 7,
                origin: "http://10.0.0.1:8080".into(),
                host: Some("gateway.orbit".into()),
            }),
            orbit_certificate: false,
            router_sources: Vec::new(),
        };
        let text = render(&site, "/var/lib/orbit/caddy/hibernation", CERTS, PROD);
        assert_eq!(
            text,
            "# Managed by Orbit: route 4. route.caddy_converge rewrites this file.\n\
             https://shop.orbit {\n    tls internal\n    @orbit_probe header X-Orbit-Probe 1\n    \
             log_skip @orbit_probe\n    log_skip @orbit_asleep\n    log {\n        \
             output file /var/lib/orbit/caddy/hibernation/app-instance-7.log {\n            roll_size 1MiB\n            \
             roll_keep 1\n        }\n    }\n    @orbit_asleep {\n        not header X-Orbit-Probe 1\n        file {\n            \
             root /var/lib/orbit/caddy/hibernation\n            try_files /app-instance-7.asleep\n        }\n    }\n    \
             route {\n        forward_auth @orbit_asleep http://10.0.0.1:8080 {\n            \
             uri /api/v1/runtime-activations/app-instance/7\n            header_up Host gateway.orbit\n        }\n        \
             reverse_proxy http://10.0.3.7:8080 {\n            flush_interval -1\n            transport http {\n                \
             read_timeout 1h\n                response_header_timeout 1h\n                network_proxy none\n            }\n        }\n    }\n}\n"
        );
        let parsed = parse(&json!({"sites": [{"id": 4, "domain": "shop.orbit", "publication": "private",
            "upstream": "http://10.0.3.7:8080",
            "wake": {"instance_id": 7, "activation_origin": "http://10.0.0.1:8080", "activation_host": "gateway.orbit"}}]}))
        .unwrap();
        assert_eq!(parsed[0], site);
        for bad in [
            json!({"instance_id": 0, "activation_origin": "http://x"}),
            json!({"instance_id": 7, "activation_origin": "ftp://x"}),
            json!({"instance_id": 7, "activation_origin": "http://x {"}),
            json!({"instance_id": 7, "activation_origin": "http://x", "activation_host": "a/b"}),
        ] {
            let sites = json!({"sites": [{"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "http://x", "wake": bad}]});
            assert!(parse(&sites).is_err(), "{sites}");
        }
    }

    #[test]
    fn behind_a_router_a_site_serves_its_orbit_certificate_to_the_router_only() {
        let params = json!({"sites": [{"id": 5, "domain": "shop.test", "publication": "private",
            "upstream": "http://10.0.3.7:8080", "tls": "orbit", "router_sources": ["10.0.0.1", "10.6.0.1"]}]});
        let site = parse(&params).unwrap().remove(0);
        assert!(site.orbit_certificate);
        assert_eq!(
            render(&site, "/var/lib/orbit/caddy/hibernation", CERTS, PROD),
            "# Managed by Orbit: route 5. route.caddy_converge rewrites this file.\n\
             https://shop.test {\n    \
             tls /etc/orbit/caddy/certificates/shop.test/cert.pem /etc/orbit/caddy/certificates/shop.test/key.pem\n    \
             @orbit_direct not remote_ip 10.0.0.1 10.6.0.1\n    \
             handle @orbit_direct {\n        respond \"Orbit Route served by the Cluster Router\" 421\n    }\n    \
             reverse_proxy http://10.0.3.7:8080 {\n        flush_interval -1\n        transport http {\n            \
             read_timeout 1h\n            response_header_timeout 1h\n            network_proxy none\n        }\n    }\n}\n"
        );
        // Unset: the same Route without them is served directly again, with Caddy's own certificate.
        let direct = parse(
            &json!({"sites": [{"id": 5, "domain": "shop.test", "publication": "private",
            "upstream": "http://10.0.3.7:8080"}]}),
        )
        .unwrap()
        .remove(0);
        let text = render(&direct, "/var/lib/orbit/caddy/hibernation", CERTS, PROD);
        assert!(text.contains("tls internal") && !text.contains("orbit_direct"));
        for bad in [
            json!({"tls": "orbit", "publication": "public"}),
            json!({"tls": "acme"}),
            json!({"router_sources": ["10.0.0.1"]}),
            json!({"tls": "orbit", "router_sources": []}),
            json!({"tls": "orbit", "router_sources": ["10.0.0.1 {"]}),
        ] {
            let mut site = json!({"id": 5, "domain": "shop.test", "publication": "private", "upstream": "http://x"});
            for (k, v) in bad.as_object().unwrap() {
                site[k] = v.clone();
            }
            assert!(parse(&json!({"sites": [site]})).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_dev_server_route_proxies_orbit_vite_paths_to_the_dev_port() {
        let params = json!({"sites": [{
            "id": 6,
            "domain": "nckrtl.orbit",
            "publication": "private",
            "upstream": "http://10.0.3.7:8080",
            "vite_upstream": "http://10.0.3.7:5173",
            "wake": {"instance_id": 7, "activation_origin": "http://10.0.0.1:8080"}
        }]});
        let site = parse(&params).unwrap().remove(0);
        let text = render(&site, "/var/lib/orbit/caddy/hibernation", CERTS, PROD);
        assert!(text.contains("@orbit_vite {\n"), "{text}");
        assert!(
            text.contains("path /__orbit/vite /__orbit/vite/*\n"),
            "{text}"
        );
        assert!(text.contains("handle @orbit_vite {\n"), "{text}");
        assert!(
            text.contains("reverse_proxy http://10.0.3.7:5173 {"),
            "{text}"
        );
        assert!(
            text.contains("reverse_proxy http://10.0.3.7:8080 {"),
            "{text}"
        );
        assert!(text.contains("forward_auth @orbit_asleep"), "{text}");
        for bad in [
            json!({"id": 6, "domain": "a.orbit", "publication": "private", "upstream": "http://x:8080", "vite_upstream": "ftp://x:5173"}),
            json!({"id": 6, "domain": "a.orbit", "publication": "private", "upstream": "http://x:8080", "vite_upstream": "http://x:5173 {"}),
            json!({"id": 6, "domain": "a.orbit", "publication": "private", "release": 3, "vite_upstream": "http://x:5173"}),
        ] {
            assert!(parse(&json!({"sites": [bad]})).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_production_site_waits_for_its_upstream_file_without_failing_the_others() {
        let production = tempfile::tempdir().unwrap();
        let root = production.path().to_str().unwrap();
        fs::create_dir_all(production.path().join("12")).unwrap();
        fs::write(upstream_file(root, 12), "reverse_proxy 10.0.0.2:8080\n").unwrap();
        let params = json!({"sites": [
            {"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "http://127.0.0.1:1"},
            {"id": 2, "domain": "live.orbit", "publication": "private", "release": 12},
            {"id": 3, "domain": "cloning.orbit", "publication": "private", "release": 13},
        ]});
        let (sites, skipped) = ready(parse(&params).unwrap(), root);
        let served: Vec<_> = sites.iter().map(|s| s.id).collect();
        assert_eq!(served, vec![1, 2]);
        assert_eq!(skipped, vec![3]);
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
    fn guard_param_accepts_null_or_64_hex_sha256() {
        assert_eq!(parse_guard(&Value::Null).unwrap(), None);
        let hex = "a".repeat(64);
        assert_eq!(
            parse_guard(&json!({"sha256": hex})).unwrap(),
            Some("a".repeat(64))
        );
        assert!(parse_guard(&json!({"sha256": "short"})).is_err());
        assert!(parse_guard(&json!("nope")).is_err());
    }

    #[test]
    fn private_site_serves_loopback_http_when_caddy_runs_on_a_local_http_port() {
        let site = Site {
            id: 42,
            domain: "nckrtl.omega".into(),
            public: false,
            upstream: Upstream::Url("http://10.253.2.15:8080".into()),
            vite_upstream: None,
            wake: None,
            orbit_certificate: false,
            router_sources: vec![],
        };
        let plain = render_for(&site, "/h", "/c", "/p", false);
        assert!(plain.contains("https://nckrtl.omega {"));
        assert!(!plain.contains("http://nckrtl.omega {"));

        let local = render_for(&site, "/h", "/c", "/p", true);
        assert!(local.contains("https://nckrtl.omega {"));
        assert!(local.contains("http://nckrtl.omega {"));
        assert!(local.contains("@orbit_not_local not remote_ip 127.0.0.1 ::1"));
        assert!(local.contains("redir https://{host}{uri} permanent"));
        assert_eq!(
            local
                .matches("reverse_proxy http://10.253.2.15:8080")
                .count(),
            2
        );

        // Public sites do not get a duplicate http:// block.
        let public = Site {
            public: true,
            ..site
        };
        let pub_rendered = render_for(&public, "/h", "/c", "/p", true);
        assert!(!pub_rendered.contains("http://nckrtl.omega {"));
    }

    mod lock_tests {
        use super::*;
        use std::collections::{HashMap, HashSet};
        use std::os::unix::fs::MetadataExt as _;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier, Mutex};
        use std::time::Duration;

        use orbit_host::{LOCK_WAIT, System, caddy_sites_revision, lock_private};
        use sha2::{Digest as _, Sha256};

        use crate::executor::roles::Owned;

        fn sha256_hex(bytes: &[u8]) -> String {
            Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        }

        struct SharedHost {
            root: PathBuf,
            blobs: Mutex<HashMap<String, Vec<u8>>>,
            in_critical: AtomicUsize,
            interleaved: AtomicBool,
            reloads: AtomicUsize,
            uid: u32,
            gid: u32,
        }

        impl SharedHost {
            fn new(root: PathBuf) -> Arc<Self> {
                fs::create_dir_all(root.join("etc/orbit/caddy/sites")).unwrap();
                fs::create_dir_all(root.join("run/lock")).unwrap();
                fs::set_permissions(
                    root.join("etc/orbit/caddy"),
                    fs::Permissions::from_mode(0o755),
                )
                .unwrap();
                fs::set_permissions(
                    root.join("etc/orbit/caddy/sites"),
                    fs::Permissions::from_mode(0o755),
                )
                .unwrap();
                let meta = fs::metadata(&root).unwrap();
                Arc::new(Self {
                    root,
                    blobs: Mutex::new(HashMap::new()),
                    in_critical: AtomicUsize::new(0),
                    interleaved: AtomicBool::new(false),
                    reloads: AtomicUsize::new(0),
                    uid: meta.uid(),
                    gid: meta.gid(),
                })
            }
        }

        #[derive(Clone)]
        struct HostHandle(Arc<SharedHost>);

        impl System for HostHandle {
            fn root(&self) -> &Path {
                &self.0.root
            }
            fn root_ids(&self) -> (u32, u32) {
                (self.0.uid, self.0.gid)
            }
            fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
                if argv.iter().any(|a| a == "validate" || a == "reload") {
                    if self.0.in_critical.fetch_add(1, Ordering::SeqCst) > 0 {
                        self.0.interleaved.store(true, Ordering::SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(6));
                    self.0.in_critical.fetch_sub(1, Ordering::SeqCst);
                }
                if argv.first().map(String::as_str) == Some("systemctl")
                    && argv.get(1).map(String::as_str) == Some("reload")
                {
                    self.0.reloads.fetch_add(1, Ordering::SeqCst);
                }
                Ok(String::new())
            }
            fn run_clean(&self, _limit: Duration, _argv: &[String]) -> Result<String, String> {
                Ok(String::new())
            }
            fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
                self.0
                    .blobs
                    .lock()
                    .unwrap()
                    .get(sha256)
                    .cloned()
                    .ok_or_else(|| "missing".into())
            }
            fn user(&self, _name: &str) -> Result<u32, String> {
                Ok(self.0.uid)
            }
            fn group(&self, _name: &str) -> Result<u32, String> {
                Ok(self.0.gid)
            }
        }

        impl caddy::PublishSystem for HostHandle {
            fn put_blob(&mut self, bytes: Vec<u8>) -> Value {
                let digest = sha256_hex(&bytes);
                self.0.blobs.lock().unwrap().insert(digest.clone(), bytes);
                json!({"blob": {"sha256": digest}})
            }
        }

        fn test_server() -> caddy::Server {
            caddy::Server {
                unit: "orbit-caddy.service".into(),
                caddyfile: "/etc/orbit/caddy/Caddyfile".into(),
                user: "orbit-caddy".into(),
                group: "orbit-caddy".into(),
                binary: "/opt/orbit/caddy/2.11.7/caddy".into(),
                home: "/var/lib/orbit/caddy".into(),
                adopted: false,
            }
        }

        #[test]
        fn role_converge_and_route_converge_in_parallel_never_interleave() {
            let dir = tempfile::tempdir().unwrap();
            let shared = SharedHost::new(dir.path().to_path_buf());
            let initial_cf = "{\n\thttp_port 80\n}\nimport /etc/orbit/caddy/sites/*.caddy\n";
            fs::write(dir.path().join("etc/orbit/caddy/Caddyfile"), initial_cf).unwrap();
            fs::set_permissions(
                dir.path().join("etc/orbit/caddy/Caddyfile"),
                fs::Permissions::from_mode(0o640),
            )
            .unwrap();

            let lock_path = "/run/lock/orbit/caddy.lock";
            let server = test_server();
            let barrier = Arc::new(Barrier::new(3));

            let h1 = HostHandle(Arc::clone(&shared));
            let s1 = server.clone();
            let b1 = Arc::clone(&barrier);
            let role_caddyfile = std::thread::spawn(move || {
                let mut h = h1;
                b1.wait();
                for i in 0..8 {
                    let action = caddy::Publish::Caddyfile {
                        owned: Owned::new(
                            "/etc/orbit/caddy/Caddyfile",
                            "root",
                            "orbit-caddy",
                            0o640,
                        ),
                        content: format!(
                            "{{\n\thttp_port {}\n}}\nimport /etc/orbit/caddy/sites/*.caddy\n",
                            8080 + i
                        ),
                        server: s1.clone(),
                        lock: lock_path.into(),
                        reload: CaddyReload::IfChangedAndActive,
                    };
                    assert!(caddy::run_publish_with(&mut h, &action, &HashSet::new()).unwrap());
                }
            });

            let h2 = HostHandle(Arc::clone(&shared));
            let s2 = server.clone();
            let b2 = Arc::clone(&barrier);
            let route_converge = std::thread::spawn(move || {
                let mut h = h2;
                b2.wait();
                for i in 0..8 {
                    let (uid, gid) = h.root_ids();
                    let held = lock_private(&h, lock_path, uid, gid, LOCK_WAIT).unwrap();
                    let desired = BTreeMap::from([(
                        format!("route-app-{i}.orbit.caddy"),
                        format!("https://app-{i}.orbit {{\n\trespond \"ok\"\n}}\n"),
                    )]);
                    let out = publish_sites_with(
                        &mut h,
                        &s2,
                        "/etc/orbit/caddy/sites",
                        lock_path,
                        ROUTE_FILE_PREFIX,
                        &desired,
                        None,
                        CaddyReload::IfChanged,
                        &held,
                    )
                    .unwrap();
                    assert_eq!(out["reloaded"], true);
                }
            });

            let h3 = HostHandle(Arc::clone(&shared));
            let s3 = server;
            let b3 = Arc::clone(&barrier);
            let ws_role = std::thread::spawn(move || {
                let mut h = h3;
                b3.wait();
                for i in 0..4 {
                    let install = caddy::Publish::Site {
                        owned: Owned::new(
                            "/etc/orbit/caddy/sites/websocket-registry.caddy",
                            "root",
                            "orbit-caddy",
                            0o640,
                        ),
                        sites_dir: "/etc/orbit/caddy/sites".into(),
                        name: "websocket-registry.caddy".into(),
                        content: format!("https://127.0.0.1:8792 {{\n\trespond \"v{i}\"\n}}\n"),
                        server: s3.clone(),
                        lock: lock_path.into(),
                        reload: CaddyReload::IfChangedAndActive,
                    };
                    caddy::run_publish_with(&mut h, &install, &HashSet::new()).unwrap();
                    let remove = caddy::Publish::RemoveSites {
                        sites_dir: "/etc/orbit/caddy/sites".into(),
                        names: vec![
                            "websocket-registry.caddy".into(),
                            "websocket-instances.caddy".into(),
                        ],
                        server: s3.clone(),
                        lock: lock_path.into(),
                        reload_when: vec![],
                    };
                    caddy::run_publish_with(&mut h, &remove, &HashSet::new()).unwrap();
                }
            });

            role_caddyfile.join().unwrap();
            route_converge.join().unwrap();
            ws_role.join().unwrap();

            assert!(
                !shared.interleaved.load(Ordering::SeqCst),
                "role converge and route converge interleaved inside Caddy publication"
            );
            assert_eq!(
                fs::metadata(dir.path().join("run/lock/orbit"))
                    .unwrap()
                    .mode()
                    & 0o7777,
                0o700
            );
            assert_eq!(
                fs::metadata(dir.path().join("run/lock/orbit/caddy.lock"))
                    .unwrap()
                    .mode()
                    & 0o7777,
                0o600
            );
            assert!(
                dir.path()
                    .join("etc/orbit/caddy/sites/route-app-7.orbit.caddy")
                    .is_file()
            );
            assert!(
                !dir.path()
                    .join("etc/orbit/caddy/sites/websocket-registry.caddy")
                    .exists()
            );
            assert!(
                fs::read_to_string(dir.path().join("etc/orbit/caddy/Caddyfile"))
                    .unwrap()
                    .contains("http_port 8087")
            );
        }

        #[test]
        fn stale_revision_is_refused_for_route_publish() {
            let dir = tempfile::tempdir().unwrap();
            let shared = SharedHost::new(dir.path().to_path_buf());
            let mut h = HostHandle(Arc::clone(&shared));
            let server = test_server();
            let lock_path = "/run/lock/orbit/caddy.lock";
            fs::write(
                dir.path().join("etc/orbit/caddy/Caddyfile"),
                "{\n}\nimport /etc/orbit/caddy/sites/*.caddy\n",
            )
            .unwrap();
            fs::set_permissions(
                dir.path().join("etc/orbit/caddy/Caddyfile"),
                fs::Permissions::from_mode(0o640),
            )
            .unwrap();

            let rev1 =
                caddy_sites_revision(&h, "/etc/orbit/caddy/Caddyfile", "/etc/orbit/caddy/sites")
                    .unwrap();
            let (uid, gid) = h.root_ids();
            let held = lock_private(&h, lock_path, uid, gid, LOCK_WAIT).unwrap();
            let first = BTreeMap::from([(
                "route-one.orbit.caddy".into(),
                "https://one.orbit {}\n".into(),
            )]);
            let out = publish_sites_with(
                &mut h,
                &server,
                "/etc/orbit/caddy/sites",
                lock_path,
                ROUTE_FILE_PREFIX,
                &first,
                Some(&rev1),
                CaddyReload::IfChanged,
                &held,
            )
            .unwrap();
            assert_eq!(out["reloaded"], true);
            let reloads_after_first = shared.reloads.load(Ordering::SeqCst);

            // Publishing another set with the stale rev1 guard is refused and performs no write or reload.
            let second = BTreeMap::from([(
                "route-two.orbit.caddy".into(),
                "https://two.orbit {}\n".into(),
            )]);
            let err = publish_sites_with(
                &mut h,
                &server,
                "/etc/orbit/caddy/sites",
                lock_path,
                ROUTE_FILE_PREFIX,
                &second,
                Some(&rev1),
                CaddyReload::IfChanged,
                &held,
            )
            .unwrap_err();
            assert!(
                err.starts_with("owned_revision_conflict:"),
                "expected owned_revision_conflict, got: {err}"
            );
            assert_eq!(shared.reloads.load(Ordering::SeqCst), reloads_after_first);
            assert!(
                dir.path()
                    .join("etc/orbit/caddy/sites/route-one.orbit.caddy")
                    .is_file()
            );
            assert!(
                !dir.path()
                    .join("etc/orbit/caddy/sites/route-two.orbit.caddy")
                    .exists()
            );
        }
    }
}
