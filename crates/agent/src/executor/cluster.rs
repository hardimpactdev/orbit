//! The Cluster Router's node work: `cluster.router_prepare`, `cluster.router_publish`, `cluster.router_probe` and
//! `cluster.router_withdraw`.
//!
//! The Gateway runs Orbit's `cluster:router:set` order (`docs/cli/cluster/router-set.mmd`) and sends one of these at
//! each node step; `dev/cluster-contract.md` holds the order. The Router's Caddy serves each Cluster Route at its domain
//! with a Gateway-signed certificate and forwards it over HTTPS to the member nodes that host it, checking their
//! certificates with the Orbit root CA: Orbit's Router site (`route_publication/caddy/routes.rs`: `router_proxy`).
//! Only the Cluster's members reach the Router's sites (its LAN ingress). `cluster:activate` and `:deactivate` send
//! `cluster.router_publish` with the Cluster's whole site list, or with none.
//!
//! Each Router site is one file, `sites/router-<domain>.caddy`, beside the node's own Route files; the publish is the
//! validate-then-swap of `route.caddy_converge` ([`route::publish`]).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};

use super::{Context, roles, route, tls};

const ROUTER_FILE_PREFIX: &str = "router-";

/// One Cluster Route as the Router serves it.
#[derive(Debug, Clone, PartialEq)]
pub struct RouterSite {
    pub id: i64,
    pub domain: String,
    /// `host:port` of each member Caddy that serves the Route.
    pub upstreams: Vec<String>,
    /// On a wildcard site only: the upstream name is the visited name's first label plus this suffix. `*.old.test`
    /// with `.test` sends `shop.old.test` to the upstream as `shop.test`.
    pub forward_suffix: Option<String>,
}

/// `router-<domain>.caddy`; a wildcard's `*` becomes `_wildcard_`.
pub fn file_name(domain: &str) -> String {
    format!(
        "{ROUTER_FILE_PREFIX}{}.caddy",
        domain.replace('*', "_wildcard_")
    )
}

fn domain_of(file: &str) -> Option<String> {
    let name = file
        .strip_prefix(ROUTER_FILE_PREFIX)?
        .strip_suffix(".caddy")?;
    Some(name.replace("_wildcard_", "*"))
}

/// `host:port`: an IPv4 address, a bracketed IPv6 address or a DNS name, and a port.
fn valid_upstream(upstream: &str) -> bool {
    let Some((host, port)) = upstream.rsplit_once(':') else {
        return false;
    };
    let host_ok = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(v6) => v6.parse::<std::net::Ipv6Addr>().is_ok(),
        None => {
            host.parse::<std::net::Ipv4Addr>().is_ok()
                || (tls::valid_domain(host) && !host.starts_with('*'))
        }
    };
    host_ok && port.parse::<u16>().is_ok_and(|p| p > 0)
}

fn parse_sites(v: &Value) -> Result<Vec<RouterSite>, String> {
    let list = v
        .as_array()
        .filter(|l| l.len() <= tls::MAX_NAMES)
        .ok_or("route.input_invalid: params.sites must be a list of at most 256")?;
    let mut seen = std::collections::BTreeSet::new();
    list.iter()
        .map(|v| {
            let id = v["id"]
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or("route.input_invalid: site.id must be a positive integer")?;
            let domain = v["domain"]
                .as_str()
                .filter(|d| tls::valid_domain(d))
                .ok_or("route.input_invalid: site.domain must be a domain name")?;
            if !seen.insert(domain) {
                return Err(format!("route.input_invalid: domain {domain} is sent twice"));
            }
            let upstreams: Vec<String> = v["upstreams"]
                .as_array()
                .filter(|u| !u.is_empty() && u.len() <= 64)
                .ok_or_else(|| format!("route.input_invalid: {domain} needs 1 to 64 upstreams"))?
                .iter()
                .map(|u| {
                    u.as_str()
                        .filter(|u| valid_upstream(u))
                        .map(String::from)
                        .ok_or_else(|| {
                            format!("route.input_invalid: an upstream of {domain} is not host:port")
                        })
                })
                .collect::<Result<_, _>>()?;
            let forward_suffix = match &v["forward_suffix"] {
                Value::Null => None,
                Value::String(suffix)
                    if domain.starts_with("*.")
                        && suffix
                            .strip_prefix('.')
                            .is_some_and(|rest| !rest.starts_with('*') && tls::valid_domain(&format!("a.{rest}"))) =>
                {
                    Some(suffix.clone())
                }
                _ => {
                    return Err(format!(
                        "route.input_invalid: forward_suffix of {domain} must be a .name on a wildcard site"
                    ));
                }
            };
            Ok(RouterSite {
                id,
                domain: domain.into(),
                upstreams,
                forward_suffix,
            })
        })
        .collect()
}

/// A Router site (Orbit's `ordinary` site around `router_proxy`): the Gateway-signed certificate, the LAN ingress
/// (`sources` and the node itself; every other visitor's connection is aborted), and an HTTPS proxy to the member
/// Caddies with the Route's name and the Orbit root. Several upstreams are a round-robin pool that never replays a
/// request and answers 503 when every member fails, as Orbit's production pool. Members are fleet addresses, so the
/// request never takes the egress proxy the node's environment may name (`network_proxy none`).
pub fn render(site: &RouterSite, certificates: &str, root: &str, sources: &[String]) -> String {
    let host = match &site.forward_suffix {
        // Host labels count from the right; the wildcard is the label left of the site's own.
        Some(suffix) => format!(
            "{{http.request.host.labels.{}}}{suffix}",
            site.domain.split('.').count() - 1
        ),
        None => site.domain.clone(),
    };
    let upstreams = site
        .upstreams
        .iter()
        .map(|u| format!("https://{u}"))
        .collect::<Vec<_>>()
        .join(" ");
    let (pool, unavailable) = if site.upstreams.len() > 1 {
        (
            "\n        lb_policy round_robin\n        lb_retries 0\n        fail_duration 10s",
            "\n    handle_errors {\n        @orbit_unavailable `{err.status_code} == 502`\n        \
             handle @orbit_unavailable {\n            header Cache-Control \"no-store\"\n            \
             header Content-Type \"text/plain; charset=utf-8\"\n            \
             respond \"Orbit Route unavailable\" 503\n        }\n    }",
        )
    } else {
        ("", "")
    };
    let mut admitted = vec!["127.0.0.0/8".to_string(), "::1".to_string()];
    admitted.extend(sources.iter().cloned());
    format!(
        "# Managed by Orbit: route {id} on the Cluster Router. cluster.router_publish rewrites this file.\n\
         https://{domain} {{\n    \
         {tls}\n    \
         @orbit_outsider not remote_ip {admitted}\n    \
         abort @orbit_outsider\n    \
         reverse_proxy {upstreams} {{\n        \
         header_up Host {host}{pool}\n        \
         transport http {{\n            \
         tls_server_name {host}\n            \
         tls_trust_pool file {root}\n            \
         network_proxy none\n        \
         }}\n    \
         }}{unavailable}\n\
         }}\n",
        id = site.id,
        domain = site.domain,
        tls = tls::directive(certificates, &site.domain),
        admitted = admitted.join(" "),
    )
}

fn caddy_gid(s: &roles::Settings) -> Result<u32, String> {
    route::group_id(&roles::caddy::server(s).group)
}

fn prepare_steps(s: &roles::Settings) -> Vec<roles::Step> {
    roles::caddy::install(&s.effective())
}

/// `cluster.router_prepare`: no params. Installs the node's Caddy as the roles do (an existing install is left as it
/// is), so the candidate can take Router sites. Answers `{"changed", "steps"}`.
pub fn prepare(ctx: &Context, params: &Value) -> Result<Value, String> {
    if !(params.is_null() || params.as_object().is_some_and(|o| o.is_empty())) {
        return Err("route.input_invalid: cluster.router_prepare takes no params".into());
    }
    let steps = roles::run(&prepare_steps(&ctx.roles))?;
    let changed = steps.iter().filter(|s| s["changed"] == true).count();
    Ok(json!({"changed": changed, "steps": steps}))
}

/// The checked params of `cluster.router_publish`.
struct Publish {
    root_ca: String,
    sources: Vec<String>,
    sites: Vec<RouterSite>,
    certificates: Vec<tls::Certificate>,
}

fn parse_publish(params: &Value) -> Result<Publish, String> {
    if !params["cluster_id"].as_i64().is_some_and(|id| id > 0) {
        return Err("route.input_invalid: params.cluster_id must be a positive integer".into());
    }
    let root_ca = params["root_ca"]
        .as_str()
        .ok_or("route.input_invalid: params.root_ca is required")?
        .to_string();
    let sources = tls::sources(&params["sources"], 0)
        .map_err(|e| format!("route.input_invalid: params.sources {e}"))?;
    Ok(Publish {
        root_ca,
        sources,
        sites: parse_sites(&params["sites"])?,
        certificates: tls::parse_certificates(&params["certificates"])?,
    })
}

/// `cluster.router_publish`: params `{"cluster_id", "root_ca", "sources", "sites": [{"id", "domain", "upstreams",
/// "forward_suffix"?}], "certificates": [{"domain", "certificate"}]}`. The Router serves exactly `sites`: it writes the
/// Orbit root, installs the certificates beside the keys `tls.certificate_request` made, validates the whole site list
/// and swaps it in. `sites: []` withdraws every Router site but keeps their certificates.
pub fn publish(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p = parse_publish(params)?;
    let s = &ctx.roles;
    let folder = tls::certificates(s);
    let root = tls::root_ca(s);
    let mut desired = BTreeMap::new();
    for site in &p.sites {
        desired.insert(
            file_name(&site.domain),
            render(site, &folder, &root, &p.sources),
        );
    }
    let lock = route::lock(s)?;
    let gid = caddy_gid(s)?;
    let owner = tls::Owner::caddy(gid);
    let root_changed = tls::write_root_ca(&root, &p.root_ca, owner)?;
    let installed = tls::install(s, &p.certificates, gid, &lock)?;
    for site in &p.sites {
        let cert = format!(
            "{folder}/{}/cert.pem",
            site.domain.replace('*', "_wildcard_")
        );
        if !Path::new(&cert).is_file() {
            return Err(format!(
                "caddy.certificate_invalid: {} has no certificate on this node",
                site.domain
            ));
        }
    }
    // Caddy reads certificate and trust files when it loads its configuration.
    let reload = if (root_changed || !installed.is_empty()) && !desired.is_empty() {
        orbit_host::CaddyReload::Always
    } else {
        orbit_host::CaddyReload::IfChanged
    };
    let mut out = route::publish_sites(s, ROUTER_FILE_PREFIX, &desired, None, reload, &lock)
        .map_err(|e| format!("route.publish_failed: {e}"))?;
    out["certificates_changed"] = json!(installed);
    out["root_ca_changed"] = json!(root_changed);
    Ok(out)
}

/// `cluster.router_probe`: params `{"probes": [{"domain", "address"}]}`. From the Router, one TLS handshake with each
/// `address` (`host:port`) for `domain`, which must present a certificate the Orbit root accepts for that name. The
/// Gateway sends one probe per member upstream of each Route, and one per Route at the Router's own HTTPS port.
/// Answers `{"probed"}`; any refusal fails with `route.probe_failed` and lists every refused probe.
pub fn probe(ctx: &Context, params: &Value) -> Result<Value, String> {
    let list = params["probes"]
        .as_array()
        .filter(|l| !l.is_empty() && l.len() <= tls::MAX_NAMES)
        .ok_or("route.input_invalid: params.probes must list 1 to 256 probes")?;
    let probes = list
        .iter()
        .map(|p| {
            let domain = p["domain"]
                .as_str()
                .filter(|d| tls::valid_domain(d) && !d.starts_with('*'))
                .ok_or("route.input_invalid: probe.domain must be a domain name")?;
            let address = p["address"]
                .as_str()
                .filter(|a| valid_upstream(a))
                .ok_or("route.input_invalid: probe.address must be host:port")?;
            Ok((domain.to_string(), address.to_string()))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let root = tls::root_ca(&ctx.roles);
    if !Path::new(&root).is_file() {
        return Err(
            "route.probe_failed: the Orbit root CA is not on this node; publish the Router first"
                .into(),
        );
    }
    let mut probed = Vec::new();
    let mut refused = Vec::new();
    for (domain, address) in probes {
        match tls::probe(&root, &address, &domain) {
            Ok(()) => probed.push(json!({"domain": domain, "address": address})),
            Err(e) => refused.push(format!("{domain} at {address}: {e}")),
        }
    }
    if !refused.is_empty() {
        return Err(format!("route.probe_failed: {}", refused.join("; ")));
    }
    Ok(json!({"probed": probed}))
}

/// `cluster.router_withdraw`: no params. Removes every Router site and reloads Caddy, then removes the certificates
/// of the withdrawn domains that no Route of the node still serves. Caddy and its packages stay, as Orbit's unset
/// leaves them. Answers `{"removed", "certificates_removed"}`.
pub fn withdraw(ctx: &Context, params: &Value) -> Result<Value, String> {
    if !(params.is_null() || params.as_object().is_some_and(|o| o.is_empty())) {
        return Err("route.input_invalid: cluster.router_withdraw takes no params".into());
    }
    let s = &ctx.roles;
    let lock = route::lock(s)?;
    let out = route::publish(s, ROUTER_FILE_PREFIX, &BTreeMap::new(), &lock)
        .map_err(|e| format!("route.withdraw_failed: {e}"))?;
    let left = route::site_files(s)?;
    let folder = tls::certificates(s);
    let mut certificates_removed = Vec::new();
    for domain in out["removed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| domain_of(f.as_str()?))
    {
        if left.contains(&route::file_name(&domain)) {
            continue;
        }
        if tls::remove(&folder, &domain).map_err(|e| format!("route.withdraw_failed: {e}"))? {
            certificates_removed.push(domain);
        }
    }
    Ok(json!({
        "removed": out["removed"],
        "reloaded": out["reloaded"],
        "certificates_removed": certificates_removed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CERTS: &str = "/etc/orbit/caddy/certificates";
    const ROOT: &str = "/etc/orbit/caddy/certificates/orbit-root-ca.pem";

    fn site(domain: &str, upstreams: &[&str]) -> RouterSite {
        RouterSite {
            id: 12,
            domain: domain.into(),
            upstreams: upstreams.iter().map(|u| u.to_string()).collect(),
            forward_suffix: None,
        }
    }

    #[test]
    fn a_router_site_forwards_over_https_with_the_route_name() {
        let text = render(
            &site("shop.test", &["10.0.0.2:443"]),
            CERTS,
            ROOT,
            &["10.0.0.0/24".into(), "10.6.0.0/24".into()],
        );
        assert_eq!(
            text,
            "# Managed by Orbit: route 12 on the Cluster Router. cluster.router_publish rewrites this file.\n\
             https://shop.test {\n    \
             tls /etc/orbit/caddy/certificates/shop.test/cert.pem /etc/orbit/caddy/certificates/shop.test/key.pem\n    \
             @orbit_outsider not remote_ip 127.0.0.0/8 ::1 10.0.0.0/24 10.6.0.0/24\n    \
             abort @orbit_outsider\n    \
             reverse_proxy https://10.0.0.2:443 {\n        \
             header_up Host shop.test\n        \
             transport http {\n            \
             tls_server_name shop.test\n            \
             tls_trust_pool file /etc/orbit/caddy/certificates/orbit-root-ca.pem\n            \
             network_proxy none\n        \
             }\n    }\n}\n"
        );
    }

    #[test]
    fn a_pool_round_robins_without_replay_and_answers_503() {
        let text = render(
            &site("shop.test", &["10.0.0.2:443", "10.0.0.3:443"]),
            CERTS,
            ROOT,
            &[],
        );
        assert!(text.contains("reverse_proxy https://10.0.0.2:443 https://10.0.0.3:443 {"));
        assert!(
            text.contains("lb_policy round_robin\n        lb_retries 0\n        fail_duration 10s")
        );
        assert!(text.contains("respond \"Orbit Route unavailable\" 503"));
        // With no sources only the node itself is admitted: a deactivated Cluster's Router serves no member.
        assert!(text.contains("@orbit_outsider not remote_ip 127.0.0.0/8 ::1\n"));
    }

    #[test]
    fn the_old_orbit_wildcard_keeps_the_visited_label() {
        let old = RouterSite {
            forward_suffix: Some(".test".into()),
            ..site("*.old.test", &["10.0.0.9:443"])
        };
        let text = render(&old, CERTS, ROOT, &[]);
        assert!(text.contains("https://*.old.test {"));
        assert!(text.contains("_wildcard_.old.test/cert.pem"));
        assert!(text.contains("header_up Host {http.request.host.labels.2}.test"));
        assert!(text.contains("tls_server_name {http.request.host.labels.2}.test"));
        assert_eq!(file_name("*.old.test"), "router-_wildcard_.old.test.caddy");
        assert_eq!(
            domain_of("router-_wildcard_.old.test.caddy").as_deref(),
            Some("*.old.test")
        );
        assert_eq!(domain_of("route-shop.test.caddy"), None);
    }

    #[test]
    fn publish_params_are_checked() {
        let ok = json!({"cluster_id": 3, "root_ca": "x", "sources": ["10.0.0.0/24"],
            "sites": [{"id": 1, "domain": "*.old.test", "upstreams": ["10.0.0.9:443", "[fd00::9]:443", "old.orbit:8443"],
                       "forward_suffix": ".test"}]});
        let p = parse_publish(&ok).unwrap();
        assert_eq!(p.sites[0].forward_suffix.as_deref(), Some(".test"));
        assert_eq!(p.sites[0].upstreams.len(), 3);
        let bad_sites = [
            json!([{"id": 1, "domain": "shop.test", "upstreams": []}]),
            json!([{"id": 0, "domain": "shop.test", "upstreams": ["10.0.0.2:443"]}]),
            json!([{"id": 1, "domain": "shop.test", "upstreams": ["10.0.0.2"]}]),
            json!([{"id": 1, "domain": "shop.test", "upstreams": ["https://10.0.0.2:443"]}]),
            json!([{"id": 1, "domain": "shop.test", "upstreams": ["10.0.0.2:443 {"]}]),
            json!([{"id": 1, "domain": "shop.test", "upstreams": ["10.0.0.2:443"], "forward_suffix": ".test"}]),
            json!([{"id": 1, "domain": "*.old.test", "upstreams": ["10.0.0.2:443"], "forward_suffix": "test"}]),
            json!([{"id": 1, "domain": "a.test", "upstreams": ["10.0.0.2:443"]}, {"id": 2, "domain": "a.test", "upstreams": ["10.0.0.3:443"]}]),
        ];
        for sites in bad_sites {
            let mut p = ok.clone();
            p["sites"] = sites.clone();
            let e = parse_publish(&p).err().unwrap_or_default();
            assert!(e.starts_with("route.input_invalid: "), "{sites}: {e}");
        }
        for (key, value) in [
            ("cluster_id", json!(0)),
            ("root_ca", Value::Null),
            ("sources", json!(["nope"])),
        ] {
            let mut p = ok.clone();
            p[key] = value;
            assert!(parse_publish(&p).is_err(), "{key}");
        }
    }

    #[test]
    fn prepare_and_withdraw_take_no_params() {
        let ctx = crate::executor::tests::ctx();
        for f in [prepare, withdraw] {
            let e = f(&ctx, &json!({"x": 1})).unwrap_err();
            assert!(e.starts_with("route.input_invalid: "), "{e}");
        }
        let e = probe(
            &ctx,
            &json!({"probes": [{"domain": "*.old.test", "address": "10.0.0.2:443"}]}),
        )
        .unwrap_err();
        assert!(e.starts_with("route.input_invalid: "), "{e}");
        let e = probe(
            &ctx,
            &json!({"probes": [{"domain": "shop.test", "address": "10.0.0.2:443"}]}),
        )
        .unwrap_err();
        assert!(
            e.starts_with("route.probe_failed: the Orbit root CA is not on this node"),
            "{e}"
        );
    }

    #[test]
    fn router_prepare_uses_effective_caddy_ports() {
        let mut ctx = crate::executor::tests::ctx();
        ctx.roles.http_port = 80;
        ctx.roles.https_port = 443;
        ctx.roles
            .save_role_settings(&orbit_proto::RoleSettings {
                caddy_http_port: Some(8480),
                caddy_https_port: Some(8444),
                ..Default::default()
            })
            .unwrap();
        let caddyfile = |steps: &[roles::Step]| {
            steps
                .iter()
                .find_map(|st| match st {
                    roles::Step::Caddy(roles::caddy::Publish::Caddyfile { content, .. }) => {
                        Some(content.clone())
                    }
                    _ => None,
                })
                .expect("a Caddyfile step")
        };
        let content = caddyfile(&prepare_steps(&ctx.roles));
        assert!(content.contains("http_port 8480"), "{content}");
        assert!(content.contains("https_port 8444"), "{content}");
        assert!(content.contains("trusted_proxies"), "{content}");

        // Clearing back to default must rewrite Caddyfile with 80/443 even if startup held 8480/8444.
        ctx.roles.http_port = 8480;
        ctx.roles.https_port = 8444;
        ctx.roles
            .save_role_settings(&orbit_proto::RoleSettings::default())
            .unwrap();
        let content = caddyfile(&prepare_steps(&ctx.roles));
        assert!(content.contains("http_port 80\n"), "{content}");
        assert!(content.contains("https_port 443\n"), "{content}");
        assert!(!content.contains("trusted_proxies"), "{content}");
        std::fs::remove_dir_all(&ctx.roles.state).unwrap();
    }
}
