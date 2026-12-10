//! Builds the node's whole Caddy configuration from the agent's [`State`] and the node's settings ([`Base`]): the
//! Gateway's sites, merged with what only the agent knows (each production Instance's live release, each sleeping
//! Instance's swapped upstream), the websocket role's servers and the certificate authority of private sites.
//!
//! A development site dials its container or the agent's `wake.sock` while it sleeps. A production site reads its
//! live release from the agent state. A full load from the Gateway only replaces the sites,
//! preserving sleeping swaps and live releases.
//!
//! Caddy counts each host's requests (`metrics.per_host`), which date an Instance's last visit ([`super::metrics`]).

use std::collections::{BTreeMap, BTreeSet};

use orbit_proto::ingress::RestrictedProxy;

use super::config::{
    Admin, AdminConfig, Apps, AutomaticHttps, Automation, CertificateAuthority, Config, FileCaPool,
    Handler, HeaderOperations, Http, Issuer, KeepAlive, Log, Logging, Matcher, Metrics,
    NetworkProxy, Pki, Policy, ProxyHeaders, ProxyResponse, ProxyRewrite, Regexp, RemoteIp,
    ResponseMatcher, ReverseProxy, Route, Server, SniMatcher, Storage, Tls, TlsConnectionPolicy,
    Transport, TransportTls, TrustedProxies, Upstream,
};
use super::site::{Dial, Publication, Site};
use super::state::{Authority, Listener, MetricsListener, State};

/// The server of the node's sites on the HTTPS port.
pub const SITES: &str = "orbit";
/// Loopback HTTP for private sites when Caddy runs behind another web server on the same host.
pub const LOOPBACK_HTTP: &str = "orbit_http";
/// Reverb's listener for Instances (websocket role).
pub const WEBSOCKET: &str = "websocket";
/// The scraper-only HTTP listener for Caddy and FrankenPHP.
pub const METRICS: &str = "orbit_metrics";
/// The certificate authority of private sites: the node's intermediate under the Fleet Root CA.
pub const AUTHORITY: &str = "orbit";
/// One hour in nanoseconds, Caddy's duration unit.
const HOUR: u64 = 3_600_000_000_000;
/// The answer of a production Route before its first release.
const UNAVAILABLE: &str = "Orbit Route unavailable";
// Caddy's resolved client IP, including forwarded addresses only from trusted proxies.
const CLIENT_IP: &str = "{http.vars.client_ip}";
const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";

/// What the configuration takes from the node's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    /// Caddy's admin socket.
    pub admin_socket: String,
    /// Caddy's storage folder: certificates, the local authority, the autosaved configuration's parent.
    pub storage: String,
    pub http_port: u16,
    pub https_port: u16,
    /// The Fleet Root CA and the node's intermediate, as files Caddy reads. Without them Caddy makes its own
    /// [`AUTHORITY`].
    pub authority: Option<Authority>,
    pub root_sha256: Option<String>,
}

impl Base {
    /// Caddy runs behind another web server on the same host (a coexistence port): loopback is trusted for forwarded
    /// headers, and private sites also answer plain HTTP from loopback.
    fn behind_front(&self) -> bool {
        self.http_port != 80
    }
}

/// The `@id` of a Route's site on the HTTPS server.
pub fn route_id(id: i64) -> String {
    format!("route-{id}")
}

/// The `@id` of a Route's loopback HTTP twin.
pub fn http_route_id(id: i64) -> String {
    format!("route-{id}-http")
}

/// The whole configuration for `state`.
pub fn config(base: &Base, state: &State) -> Config {
    let mut sites: Vec<&Site> = state.sites.values().collect();
    // A name before a wildcard that covers it; then by name, so the same state always gives the same configuration.
    sites.sort_by(|a, b| {
        let wild = |s: &Site| s.domain.starts_with("*.");
        (wild(a), &a.domain).cmp(&(wild(b), &b.domain))
    });
    let local_domains: BTreeSet<_> = sites.iter().map(|site| site.domain.as_str()).collect();

    let mut servers = BTreeMap::new();
    let logs = BTreeMap::from([(
        "default".to_owned(),
        Log {
            exclude: vec!["http.log.access".to_owned()],
        },
    )]);
    let mut https = Vec::new();
    let mut loopback = Vec::new();
    let mut private = Vec::new();
    let mut public = Vec::new();
    let mut legacy_tls = Vec::new();
    let authority = base.root_sha256.as_ref().map_or_else(
        || AUTHORITY.to_owned(),
        |hash| format!("{AUTHORITY}-{hash}"),
    );
    for site in &sites {
        let inner = site_routes(base, state, site);
        https.push(Route {
            id: Some(route_id(site.id)),
            matches: vec![host(&site.domain)],
            handle: vec![Handler::Subroute {
                routes: inner.clone(),
            }],
            terminal: true,
            ..Route::default()
        });
        match site.publication {
            Publication::Private => private.push(site.domain.clone()),
            Publication::Public => public.push(site.domain.clone()),
        }
        if base.behind_front() && site.publication == Publication::Private {
            let mut routes = vec![Route {
                matches: vec![Matcher {
                    not: vec![Matcher {
                        remote_ip: Some(RemoteIp {
                            ranges: vec!["127.0.0.1".into(), "::1".into()],
                        }),
                        ..Matcher::default()
                    }],
                    ..Matcher::default()
                }],
                handle: vec![Handler::StaticResponse {
                    status_code: Some(301),
                    abort: false,
                    headers: BTreeMap::from([(
                        "Location".to_owned(),
                        vec!["https://{http.request.host}{http.request.uri}".to_owned()],
                    )]),
                    body: None,
                }],
                ..Route::default()
            }];
            routes.extend(inner);
            loopback.push(Route {
                id: Some(http_route_id(site.id)),
                matches: vec![host(&site.domain)],
                handle: vec![Handler::Subroute { routes }],
                terminal: true,
                ..Route::default()
            });
        }
    }
    for (id, cluster) in &state.clusters {
        for (index, proxy) in cluster.proxies.iter().enumerate() {
            if let Some(authority) = &base.authority {
                if proxy.forward_tld.is_none() && local_domains.contains(proxy.domain.as_str()) {
                    continue;
                }
                let forward = proxy.forward_tld.as_ref().map(|tld| Regexp {
                    name: Some("old_orbit".into()),
                    pattern: format!(
                        r"(?i)^([a-z0-9-]+(?:\.[a-z0-9-]+)*)\.old\.{}\.?$",
                        regex::escape(tld)
                    ),
                });
                let matcher = if let Some(forward) = forward {
                    legacy_tls.push(TlsConnectionPolicy {
                        matches: SniMatcher::SniRegexp(Regexp {
                            name: None,
                            pattern: forward.pattern.clone(),
                        }),
                    });
                    let matcher = Matcher {
                        vars_regexp: BTreeMap::from([("{http.request.host}".into(), forward)]),
                        ..Matcher::default()
                    };
                    // Automatic HTTPS only discovers Host matchers when building redirects.
                    loopback.push(legacy_redirect(matcher.clone(), base.https_port));
                    matcher
                } else {
                    private.push(proxy.domain.clone());
                    host(&proxy.domain)
                };
                https.push(cluster_route(
                    *id,
                    index,
                    proxy,
                    matcher,
                    &cluster.router_sources,
                    authority,
                ));
            }
        }
    }
    // A concrete host takes precedence over a wildcard, including Cluster proxies.
    https.sort_by_key(|route| match route.matches[0].host.first() {
        Some(domain) if !domain.starts_with("*.") => 0,
        Some(_) => 1,
        None => 2,
    });
    let has_legacy = !legacy_tls.is_empty();
    if has_legacy && !(private.is_empty() && public.is_empty()) {
        legacy_tls.insert(
            0,
            tls_names(private.iter().chain(&public).cloned().collect()),
        );
    }
    let checks_peer = sites.iter().any(|site| site.authorization.is_some());
    let mut trusted_sources: BTreeSet<String> = state
        .clusters
        .values()
        .flat_map(|cluster| cluster.member_sources.iter().cloned())
        .collect();
    if base.behind_front() {
        trusted_sources.extend(["127.0.0.1/32".into(), "::1/128".into()]);
    }
    let trusted = (!trusted_sources.is_empty()).then(|| TrustedProxies {
        source: "static",
        ranges: trusted_sources.into_iter().collect(),
    });
    let trusted_proxies_strict = (checks_peer && trusted.is_some()).then_some(1);
    servers.insert(
        SITES.to_owned(),
        Server {
            automatic_https: None,
            listen: vec![format!(":{}", base.https_port)],
            routes: https,
            trusted_proxies_strict,
            trusted_proxies: trusted.clone(),
            tls_connection_policies: legacy_tls,
        },
    );
    if !loopback.is_empty() {
        servers.insert(
            LOOPBACK_HTTP.to_owned(),
            Server {
                automatic_https: None,
                listen: vec![format!(":{}", base.http_port)],
                routes: loopback,
                trusted_proxies_strict,
                trusted_proxies: trusted,
                tls_connection_policies: Vec::new(),
            },
        );
    }

    if let Some(listener) = &state.websocket.listener {
        private.push(listener.hostname.clone());
        let mut server = listener_server(listener);
        if has_legacy {
            server
                .tls_connection_policies
                .push(tls_names(vec![listener.hostname.clone()]));
        }
        servers.insert(WEBSOCKET.to_owned(), server);
    }
    if let Some(listener) = state.metrics_listener {
        servers.insert(METRICS.to_owned(), metrics_server(state, listener));
    }
    // Public names first: a private wildcard never takes a public name it covers.
    let mut policies = Vec::new();
    if !public.is_empty() {
        policies.push(Policy {
            subjects: public,
            issuers: vec![Issuer::Acme { ca: LETS_ENCRYPT }],
            on_demand: false,
        });
    }
    if !private.is_empty() {
        policies.push(Policy {
            subjects: private,
            issuers: vec![Issuer::Internal {
                ca: authority.clone(),
            }],
            on_demand: !state.clusters.is_empty(),
        });
    }
    if has_legacy {
        // Caddy's certificate policies only take host patterns. The TLS listeners above
        // limit this final policy to the legacy namespace with their SNI matchers.
        policies.push(Policy {
            subjects: Vec::new(),
            issuers: vec![Issuer::Internal {
                ca: authority.clone(),
            }],
            on_demand: true,
        });
    }

    Config {
        admin: Admin {
            listen: format!("unix/{}", base.admin_socket),
            config: AdminConfig { persist: true },
        },
        logging: Logging { logs },
        storage: Storage {
            module: "file_system",
            root: base.storage.clone(),
        },
        apps: Apps {
            http: Http {
                http_port: base.http_port,
                https_port: base.https_port,
                servers,
                metrics: Metrics { per_host: true },
            },
            tls: Tls {
                automation: Automation { policies },
            },
            pki: Some(Pki {
                certificate_authorities: BTreeMap::from([(
                    authority,
                    CertificateAuthority {
                        name: "Orbit",
                        install_trust: false,
                        root: base.authority.as_ref().map(|a| a.root.clone()),
                        intermediate: base.authority.as_ref().and_then(|a| a.intermediate.clone()),
                    },
                )]),
            }),
        },
    }
}

fn tls_names(names: Vec<String>) -> TlsConnectionPolicy {
    TlsConnectionPolicy {
        matches: SniMatcher::Sni(names),
    }
}

fn legacy_redirect(matcher: Matcher, https_port: u16) -> Route {
    let port = if https_port == 443 {
        String::new()
    } else {
        format!(":{https_port}")
    };
    Route {
        matches: vec![matcher],
        handle: vec![Handler::StaticResponse {
            status_code: Some(308),
            abort: false,
            headers: BTreeMap::from([(
                "Location".into(),
                vec![format!(
                    "https://{{http.request.host}}{port}{{http.request.uri}}"
                )],
            )]),
            body: None,
        }],
        terminal: true,
        ..Route::default()
    }
}

fn cluster_route(
    id: i64,
    index: usize,
    proxy: &orbit_proto::cluster::Proxy,
    matcher: Matcher,
    sources: &[String],
    authority: &Authority,
) -> Route {
    let name = proxy.upstream_name();
    let mut ranges = sources.to_vec();
    ranges.extend(["127.0.0.0/8".into(), "::1".into()]);
    let upstream = Handler::ReverseProxy(Box::new(ReverseProxy {
        upstreams: vec![Upstream {
            dial: proxy.upstream.clone(),
        }],
        headers: Some(ProxyHeaders {
            request: HeaderOperations {
                set: BTreeMap::from([("Host".into(), vec![name.clone()])]),
                delete: Vec::new(),
            },
        }),
        transport: Some(Transport {
            protocol: "http".into(),
            network_proxy: NetworkProxy {
                from: "none".into(),
            },
            read_timeout: Some(HOUR),
            response_header_timeout: Some(HOUR),
            // A wildcard can change SNI on every request to the same address.
            keep_alive: name.contains('{').then_some(KeepAlive { enabled: false }),
            tls: Some(TransportTls {
                server_name: Some(name),
                ca: Some(FileCaPool {
                    provider: "file".into(),
                    pem_files: vec![authority.root.certificate.clone()],
                }),
            }),
        }),
        flush_interval: Some(-1),
        ..ReverseProxy::default()
    }));
    Route {
        id: Some(format!("cluster-{id}-{index}")),
        matches: vec![matcher],
        handle: vec![Handler::Subroute {
            routes: vec![
                refuse_sources(ranges, None),
                Route {
                    handle: vec![upstream],
                    ..Route::default()
                },
            ],
        }],
        terminal: true,
        ..Route::default()
    }
}

fn metrics_server(state: &State, listener: MetricsListener) -> Server {
    let path = |path: String, handle| Route {
        matches: vec![Matcher {
            path: vec![path],
            ..Matcher::default()
        }],
        handle,
        terminal: true,
        ..Route::default()
    };
    let mut routes = vec![
        refuse_sources(vec![format!("{}/32", listener.scraper)], None),
        path("/metrics".into(), vec![Handler::Metrics {}]),
    ];
    routes.extend(state.metrics_instances().into_iter().map(|(id, ip)| {
        let port = orbit_proto::rpc::FRANKENPHP_METRICS_PORT;
        path(
            format!("/frankenphp/{id}"),
            vec![
                Handler::Rewrite {
                    uri: "/metrics".into(),
                },
                Handler::ReverseProxy(Box::new(ReverseProxy {
                    upstreams: vec![Upstream {
                        dial: format!("{ip}:{port}"),
                    }],
                    ..ReverseProxy::default()
                })),
            ],
        )
    }));
    routes.push(Route {
        handle: vec![Handler::StaticResponse {
            status_code: Some(404),
            abort: false,
            headers: BTreeMap::new(),
            body: None,
        }],
        terminal: true,
        ..Route::default()
    });
    Server {
        // Caddy starts before WireGuard, so the socket must survive boot without its address.
        listen: vec![format!(":{}", listener.port)],
        automatic_https: Some(AutomaticHttps { disable: true }),
        routes,
        trusted_proxies: None,
        trusted_proxies_strict: None,
        tls_connection_policies: Vec::new(),
    }
}

fn refuse_sources(ranges: Vec<String>, status_code: Option<u16>) -> Route {
    Route {
        matches: vec![Matcher {
            not: vec![Matcher {
                remote_ip: Some(RemoteIp { ranges }),
                ..Matcher::default()
            }],
            ..Matcher::default()
        }],
        handle: vec![Handler::StaticResponse {
            status_code,
            abort: status_code.is_none(),
            headers: BTreeMap::new(),
            body: None,
        }],
        ..Route::default()
    }
}

/// The top-level routes of site `id` in `config`, by `@id`: the HTTPS route and its loopback twin when it has one.
pub fn site_objects(config: &Config, id: i64) -> Vec<(String, Route)> {
    let wanted = [route_id(id), http_route_id(id)];
    config
        .apps
        .http
        .servers
        .values()
        .flat_map(|s| s.routes.iter())
        .filter(|r| r.id.as_ref().is_some_and(|i| wanted.contains(i)))
        .map(|r| (r.id.clone().unwrap_or_default(), r.clone()))
        .collect()
}

/// `config` with the handlers of site `ids`' top-level routes emptied, so two configurations compare equal when only
/// those routes' handlers differ.
pub fn without_handlers(config: &Config, ids: &[i64]) -> Config {
    let wanted: Vec<String> = ids
        .iter()
        .flat_map(|id| [route_id(*id), http_route_id(*id)])
        .collect();
    let mut out = config.clone();
    for server in out.apps.http.servers.values_mut() {
        for route in &mut server.routes {
            if route.id.as_ref().is_some_and(|i| wanted.contains(i)) {
                route.handle.clear();
            }
        }
    }
    out
}

fn host(domain: &str) -> Matcher {
    Matcher {
        host: vec![domain.to_owned()],
        ..Matcher::default()
    }
}

/// What Caddy dials for this site.
pub fn upstream(state: &State, site: &Site) -> Option<Dial> {
    if let Some(swap) = site.instance().and_then(|id| state.sleeping.get(&id)) {
        return Some(swap.clone());
    }
    if let Some(id) = site.release {
        return state.releases.get(&id).cloned();
    }
    site.upstream
        .as_deref()
        .and_then(|url| Dial::from_url(url).ok())
}

/// The response header of a staged ingress probe.
pub const INGRESS_CHECK_HEADER: &str = "x-orbit-ingress-check";

pub fn ingress_check_path(id: uuid::Uuid) -> String {
    format!("/__orbit/ingress/{id}")
}

fn site_routes(base: &Base, state: &State, site: &Site) -> Vec<Route> {
    let application = match upstream(state, site) {
        Some(dial) if site.restricted_proxy.is_none() || base.authority.is_some() => proxy(
            site,
            &dial,
            state,
            base.authority.as_ref(),
            site.restricted_proxy.as_ref(),
        ),
        _ => Handler::StaticResponse {
            status_code: Some(503),
            abort: false,
            headers: BTreeMap::new(),
            body: Some(UNAVAILABLE.to_owned()),
        },
    };
    let mut routes = Vec::new();
    if site.publication == Publication::Private {
        let scopes = state.clusters.values();
        let member = scopes
            .clone()
            .map(|c| &c.member_sources)
            .find(|s| !s.is_empty());
        let router = scopes.map(|c| &c.router_sources).find(|s| !s.is_empty());
        let sources = member.or_else(|| router.filter(|_| site.domain.ends_with(".prod")));
        if let Some(sources) = sources {
            // The release switch probes the same HTTPS site from its own node.
            let mut sources = sources.clone();
            sources.extend(["127.0.0.0/8".into(), "::1".into()]);
            routes.push(refuse_sources(sources, Some(421)));
        }
    }
    if let Some(check) = state.ingress_checks.get(&site.id) {
        routes.push(Route {
            matches: vec![Matcher {
                path: vec![format!("{}/*", ingress_check_path(*check))],
                ..Matcher::default()
            }],
            handle: vec![Handler::StaticResponse {
                status_code: Some(204),
                abort: false,
                headers: BTreeMap::from([
                    ("Cache-Control".into(), vec!["no-store".into()]),
                    (INGRESS_CHECK_HEADER.into(), vec![check.to_string()]),
                ]),
                body: None,
            }],
            terminal: true,
            ..Route::default()
        });
    }
    if let Some(auth) = &site.authorization {
        routes.push(Route {
            handle: vec![authorize(auth)],
            ..Route::default()
        });
    }
    let matches = site
        .restricted_proxy
        .as_ref()
        .map_or_else(Vec::new, |policy| {
            vec![Matcher {
                path: policy.paths.clone(),
                ..Matcher::default()
            }]
        });
    routes.push(Route {
        matches,
        handle: vec![application],
        ..Route::default()
    });
    if site.restricted_proxy.is_some() {
        routes.push(Route {
            handle: vec![Handler::StaticResponse {
                status_code: Some(404),
                abort: false,
                headers: BTreeMap::new(),
                body: None,
            }],
            ..Route::default()
        });
    }
    routes
}

/// Caddy's forward_auth expansion. Only a successful check continues to the application proxy.
fn authorize(auth: &orbit_proto::ingress::Authorization) -> Handler {
    let dial = Dial::http(auth.gateway.to_string());
    let mut transport = transport(&dial, false);
    transport.response_header_timeout = Some(3_000_000_000);
    Handler::ReverseProxy(Box::new(ReverseProxy {
        upstreams: vec![Upstream { dial: dial.address }],
        transport: Some(transport),
        headers: Some(ProxyHeaders {
            request: HeaderOperations {
                set: BTreeMap::from([
                    ("Host".into(), vec![auth.gateway.to_string()]),
                    (
                        orbit_proto::ingress::FORWARDED_PEER_HEADER.into(),
                        vec![CLIENT_IP.into()],
                    ),
                ]),
                delete: ["Authorization", "Cookie", "Origin", "Sec-Fetch-Site"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            },
        }),
        rewrite: Some(ProxyRewrite {
            method: "GET".into(),
            uri: auth.path.clone(),
        }),
        handle_response: vec![ProxyResponse {
            matches: ResponseMatcher {
                status_code: vec![2],
            },
            routes: vec![Route {
                handle: vec![Handler::Vars {}],
                ..Route::default()
            }],
        }],
        ..ReverseProxy::default()
    }))
}

fn cluster_upstream<'a>(state: &'a State, host: &str) -> Option<&'a str> {
    state
        .clusters
        .values()
        .flat_map(|cluster| cluster.proxies.iter())
        .find(|proxy| proxy.forward_tld.is_none() && proxy.domain == host)
        .map(|proxy| proxy.upstream.as_str())
}

/// The streaming proxy every site uses: no buffering and long requests allowed.
fn proxy(
    site: &Site,
    dial: &Dial,
    state: &State,
    authority: Option<&Authority>,
    restricted: Option<&RestrictedProxy>,
) -> Handler {
    let mut transport = transport(dial, true);
    let mut dial_address = dial.address.clone();
    let server_name = restricted.map(|policy| policy.tls_server_name.as_str());
    let headers = if let Some(name) = server_name.or_else(|| dial.production_host()) {
        if restricted.is_none()
            && let Some(member) = cluster_upstream(state, name)
        {
            dial_address = member.to_owned();
        }
        transport.tls = Some(TransportTls {
            server_name: Some(name.into()),
            ca: authority.map(|authority| FileCaPool {
                provider: "file".into(),
                pem_files: vec![authority.root.certificate.clone()],
            }),
        });
        let mut request = HeaderOperations {
            set: BTreeMap::from([("Host".into(), vec![name.into()])]),
            delete: Vec::new(),
        };
        if restricted.is_some() {
            // The stack's proxy sees this node as its peer. Carry the visitor IP resolved here.
            request
                .set
                .insert("X-Plausible-IP".into(), vec![CLIENT_IP.into()]);
            request.delete = ["CF-Connecting-IP", "B-Forwarded-For", "Forwarded"]
                .into_iter()
                .map(str::to_owned)
                .collect();
        }
        Some(ProxyHeaders { request })
    } else if site.publication == Publication::Private && dial.is_tls_ip() {
        // Private HTTPS proxy to an IP literal (e.g. a WireGuard peer) uses the Route's domain
        // as Host and TLS SNI while validating against the host's trusted root store.
        transport.tls = Some(TransportTls {
            server_name: Some(site.domain.clone()),
            ca: None,
        });
        Some(ProxyHeaders {
            request: HeaderOperations {
                set: BTreeMap::from([("Host".into(), vec![site.domain.clone()])]),
                delete: Vec::new(),
            },
        })
    } else {
        None
    };
    Handler::ReverseProxy(Box::new(ReverseProxy {
        upstreams: vec![Upstream { dial: dial_address }],
        transport: Some(transport),
        flush_interval: Some(-1),
        headers,
        ..ReverseProxy::default()
    }))
}

fn transport(dial: &Dial, long: bool) -> Transport {
    Transport {
        protocol: "http".into(),
        network_proxy: NetworkProxy {
            from: "none".into(),
        },
        read_timeout: long.then_some(HOUR),
        response_header_timeout: long.then_some(HOUR),
        tls: dial.tls.then(TransportTls::default),
        keep_alive: None,
    }
}

/// Reverb's listener for Instances: the Gateway's host name on the listener's addresses, `/internal/*` refused because
/// the agent reaches Reverb's internal endpoints directly on loopback.
fn listener_server(listener: &Listener) -> Server {
    let group = || Some("websocket".to_owned());
    Server {
        automatic_https: None,
        listen: listener
            .binds
            .iter()
            .map(|b| format!("{b}:{}", listener.port))
            .collect(),
        routes: vec![Route {
            matches: vec![host(&listener.hostname)],
            handle: vec![Handler::Subroute {
                routes: vec![
                    Route {
                        group: group(),
                        matches: vec![Matcher {
                            path: vec!["/internal/*".into()],
                            ..Matcher::default()
                        }],
                        handle: vec![Handler::StaticResponse {
                            status_code: Some(403),
                            abort: false,
                            headers: BTreeMap::new(),
                            body: None,
                        }],
                        ..Route::default()
                    },
                    Route {
                        group: group(),
                        handle: vec![Handler::ReverseProxy(Box::new(ReverseProxy {
                            upstreams: vec![Upstream {
                                dial: format!("127.0.0.1:{}", listener.upstream),
                            }],
                            ..ReverseProxy::default()
                        }))],
                        ..Route::default()
                    },
                ],
            }],
            terminal: true,
            ..Route::default()
        }],
        trusted_proxies: None,
        trusted_proxies_strict: None,
        tls_connection_policies: Vec::new(),
    }
}

#[cfg(test)]
mod tests;
