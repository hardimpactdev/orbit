//! Builds the node's whole Caddy configuration from the agent's [`State`] and the node's settings ([`Base`]): the
//! Hub's sites, merged with what only the agent knows (each production Instance's live release, each sleeping
//! Instance's swapped upstream), the websocket role's servers and the certificate authority of private sites.
//!
//! A development site dials its container or the agent's `wake.sock` while it sleeps. A production site reads its
//! live release from the agent state. A full load from the Hub only replaces the sites,
//! preserving sleeping swaps and live releases.
//!
//! Caddy counts each host's requests (`metrics.per_host`), which date an Instance's last visit ([`super::metrics`]).

use std::collections::{BTreeMap, BTreeSet};

use orbit_proto::ingress::RestrictedProxy;
use orbit_proto::pki::PublicCertificate;

use super::config::{
    Admin, AdminConfig, Apps, AutomaticHttps, Automation, CertificateAuthority, Certificates,
    Config, FileCaPool, Handler, HeaderOperations, Http, Issuer, KeepAlive, LoadedCertificate, Log,
    Logging, Matcher, Metrics, NetworkProxy, Pki, Policy, ProxyHeaders, ProxyResponse,
    ProxyRewrite, RemoteIp, ResponseMatcher, ReverseProxy, Route, Server, Storage, Tls, Transport,
    TransportTls, TrustedProxies, Upstream,
};
use super::site::{Dial, Publication, Site, within};
use super::state::{Authority, Listener, MetricsListener, State};

/// The server of the node's sites on the HTTPS port.
pub const SITES: &str = "orbit";
/// Loopback HTTP for private sites when Caddy runs behind another web server on the same host.
pub const LOOPBACK_HTTP: &str = "orbit_http";
/// The one handler that every site on [`SITES`] and [`LOOPBACK_HTTP`] consists of, with all others inside it. So its count is that of
/// the site's requests, with the code that the visitor got.
pub const SITE_HANDLER: &str = "subroute";
/// Reverb's listener for Instances (websocket role).
pub const WEBSOCKET: &str = "websocket";
/// The scraper-only HTTP listener for Caddy and FrankenPHP.
pub const METRICS: &str = "orbit_metrics";
/// Loopback HTTP origin listener that Varnish dials for edge-cached public Routes.
pub const EDGE_CACHE_ORIGIN: &str = "edge_cache_origin";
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
    /// Loopback HTTP port where Varnish listens for edge-cached public Routes.
    pub varnish_port: u16,
    /// Loopback HTTP port where Caddy's `edge_cache_origin` server accepts Varnish backend fetches.
    pub varnish_origin_port: u16,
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

/// The name of the authority of private sites in the configuration.
fn authority_name(base: &Base) -> String {
    base.root_sha256.as_ref().map_or_else(
        || AUTHORITY.to_owned(),
        |hash| format!("{AUTHORITY}-{hash}"),
    )
}

/// Deletes the certificate that Caddy made for `domain` under its own authority and keeps in its storage. It has no use for it while
/// it presents another one. Back on its own authority, it would present that old one until it ends, also when the node's CA was
/// renewed since to cover the name.
pub(crate) fn forget_own_leaf(base: &Base, domain: &str) {
    if !super::site::valid_domain(domain) {
        return;
    }
    let authority = authority_name(base);
    let kept = std::path::Path::new(&base.storage).join("certificates");
    let kept = kept.join(authority).join(domain);
    if let Err(error) = std::fs::remove_dir_all(&kept)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, path = %kept.display(), "an unused certificate stays in Caddy's storage");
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

/// The `@id` of an edge-cached Route's loopback origin twin (dialed by Varnish).
pub fn origin_route_id(id: i64) -> String {
    format!("route-{id}-origin")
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
    let mut edge_origins = Vec::new();
    let mut private = Vec::new();
    let mut public = Vec::new();
    let mut loaded = Vec::new();
    // A private name presents the certificate the Hub sent for it, or one from the node's authority.
    let mut present = |domain: &str, certificate: Option<&PublicCertificate>| match certificate {
        Some(certificate) => loaded.push(LoadedCertificate {
            certificate: certificate.chain.clone(),
            key: certificate.key.clone(),
        }),
        None => private.push(domain.to_owned()),
    };
    let authority = authority_name(base);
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
            Publication::Private => present(&site.domain, site.certificate.as_ref()),
            Publication::Public => public.push(site.domain.clone()),
        }
        if site.edge_cache.is_some() {
            edge_origins.push(edge_cache_origin_route(base, state, site));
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
    if let Some(authority) = &base.authority {
        for (id, cluster) in &state.clusters {
            for (index, proxy) in cluster.proxies.iter().enumerate() {
                // A transfer onto the Router installs the local site before its proxy is withdrawn.
                if local_domains.contains(proxy.domain.as_str()) {
                    continue;
                }
                present(&proxy.domain, proxy.certificate.as_ref());
                https.push(cluster_route(
                    *id,
                    index,
                    proxy,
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
    let checks_peer = sites
        .iter()
        .any(|site| site.authorization.is_some() || !site.clients.is_empty());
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
            },
        );
    }
    if !edge_origins.is_empty() {
        servers.insert(
            EDGE_CACHE_ORIGIN.to_owned(),
            Server {
                automatic_https: Some(AutomaticHttps { disable: true }),
                listen: vec![format!("127.0.0.1:{}", base.varnish_origin_port)],
                routes: edge_origins,
                trusted_proxies: Some(TrustedProxies {
                    source: "static",
                    ranges: vec!["127.0.0.1/32".into(), "::1/128".into()],
                }),
                trusted_proxies_strict: None,
            },
        );
    }

    if let Some(listener) = &state.websocket.listener {
        present(&listener.hostname, None);
        servers.insert(WEBSOCKET.to_owned(), listener_server(listener));
    }
    if let Some(listener) = state.metrics_listener {
        servers.insert(METRICS.to_owned(), metrics_server(state, listener));
    }
    // Public names first: a private wildcard never takes a public name it covers. Both policies name every subject
    // they cover, so a client can never make Caddy obtain a certificate for a name the node does not serve.
    let mut policies = Vec::new();
    if !public.is_empty() {
        policies.push(Policy {
            subjects: public,
            issuers: vec![Issuer::Acme { ca: LETS_ENCRYPT }],
        });
    }
    if !private.is_empty() {
        policies.push(Policy {
            subjects: private,
            issuers: vec![Issuer::Internal {
                ca: authority.clone(),
            }],
        });
    }

    Config {
        admin: Admin {
            // Mode 0600 (with RuntimeDirectoryMode=0700 and UMask=0077 in caddy.service) restricts the admin socket
            // to Caddy's user and root.
            listen: format!("unix/{}|0600", base.admin_socket),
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
                certificates: (!loaded.is_empty()).then_some(Certificates { load_pem: loaded }),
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

fn cluster_route(
    id: i64,
    index: usize,
    proxy: &orbit_proto::cluster::Proxy,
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
        matches: vec![host(&proxy.domain)],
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
                    transport: Some(transport(false, false)),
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
    }
}

/// The guard of a private site that names its own visitors' networks ([`Site::clients`]). Every connection must bring a
/// visitor from those networks, by the address Caddy resolves: a Cluster Router and a front web server on this host
/// forward theirs. A Cluster rule for the site narrows which connections count: `member`, the Router's, and `direct`,
/// the proved direct clients (`None` without such a policy).
fn own_networks(site: &Site, member: &[String], direct: Option<Vec<String>>) -> Route {
    if member.is_empty() && direct.is_none() {
        return refuse_clients(site.clients.clone());
    }
    let ruled = direct.is_some();
    let mut connections = member.to_vec();
    connections.extend(direct.unwrap_or_default());
    connections.extend(["127.0.0.0/8".into(), "::1".into()]);
    let mut admitted = vec![Matcher {
        remote_ip: Some(RemoteIp {
            ranges: connections,
        }),
        client_ip: Some(RemoteIp {
            ranges: site.clients.clone(),
        }),
        ..Matcher::default()
    }];
    // Caddy trusts the Router's addresses, so for a visit from the Router's own host it resolves the connection instead
    // of the visitor the Router names: itself, at its address in the site's networks.
    let router: Vec<String> = member
        .iter()
        .filter(|address| site.clients.iter().any(|network| within(network, address)))
        .cloned()
        .collect();
    if !router.is_empty() {
        admitted.push(Matcher {
            remote_ip: Some(RemoteIp {
                ranges: member.to_vec(),
            }),
            header: BTreeMap::from([("X-Forwarded-For".into(), router)]),
            ..Matcher::default()
        });
    }
    if ruled {
        refuse_direct(admitted)
    } else {
        refuse_unless(admitted, Some(421))
    }
}

fn refuse_sources(ranges: Vec<String>, status_code: Option<u16>) -> Route {
    let admitted = Matcher {
        remote_ip: Some(RemoteIp { ranges }),
        ..Matcher::default()
    };
    refuse_unless(vec![admitted], status_code)
}

/// Refuses every connection that none of `admitted` matches.
fn refuse_unless(admitted: Vec<Matcher>, status_code: Option<u16>) -> Route {
    Route {
        matches: vec![Matcher {
            not: admitted,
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

/// Closes the connection of every visitor outside `networks`, by the address Caddy resolved ([`CLIENT_IP`]). A front web
/// server on this host connects from loopback: its visitor counts, and loopback itself is no visitor from `networks`.
fn refuse_clients(networks: Vec<String>) -> Route {
    Route {
        matches: vec![Matcher {
            not: vec![Matcher {
                client_ip: Some(RemoteIp { ranges: networks }),
                ..Matcher::default()
            }],
            ..Matcher::default()
        }],
        handle: vec![Handler::StaticResponse {
            status_code: None,
            abort: true,
            headers: BTreeMap::new(),
            body: None,
        }],
        terminal: true,
        ..Route::default()
    }
}

/// The direct clients admitted to private `site`, or `None` when no Cluster names a direct-client policy for its exact
/// domain. Only this site's own entries count, never another site's. Any empty or invalid entry admits nobody.
fn direct_clients(state: &State, site: &Site) -> Option<Vec<String>> {
    let policies: Vec<_> = state
        .clusters
        .values()
        .flat_map(|cluster| &cluster.direct_clients)
        .filter(|policy| policy.domain == site.domain)
        .collect();
    if policies.is_empty() {
        return None;
    }
    let mut admitted = Vec::new();
    for policy in policies {
        let ranges = policy.admitted();
        if ranges.is_empty() {
            return Some(Vec::new());
        }
        for range in ranges {
            if !admitted.contains(&range) {
                admitted.push(range);
            }
        }
    }
    Some(admitted)
}

/// [`refuse_unless`] with a marked 403, which a probe tells apart from the application's own answers.
fn refuse_direct(admitted: Vec<Matcher>) -> Route {
    use orbit_proto::cluster::{DIRECT_ACCESS_DENIED, DIRECT_ACCESS_HEADER};
    let mut route = refuse_unless(admitted, Some(403));
    route.handle = vec![Handler::StaticResponse {
        status_code: Some(403),
        abort: false,
        headers: BTreeMap::from([
            (
                DIRECT_ACCESS_HEADER.into(),
                vec![DIRECT_ACCESS_DENIED.into()],
            ),
            ("Cache-Control".into(), vec!["no-store".into()]),
        ]),
        body: None,
    }];
    route.terminal = true;
    route
}

/// The top-level routes of site `id` in `config`, by `@id`: the HTTPS route, its loopback HTTP twin,
/// and its edge-cache origin twin when present.
pub fn site_objects(config: &Config, id: i64) -> Vec<(String, Route)> {
    let wanted = [route_id(id), http_route_id(id), origin_route_id(id)];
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
        .flat_map(|id| [route_id(*id), http_route_id(*id), origin_route_id(*id)])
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
    if let Some(edge_cache) = &site.edge_cache {
        let mut routes = Vec::new();
        if let Some(check) = state.ingress_checks.get(&site.id) {
            routes.push(ingress_check_route(*check));
        }
        let purge_path = orbit_proto::ingress::EDGE_CACHE_PURGE_PATH;
        routes.push(Route {
            matches: vec![Matcher {
                method: vec!["POST".into()],
                path: vec![purge_path.into()],
                header: BTreeMap::from([(
                    orbit_proto::ingress::EDGE_CACHE_PURGE_TOKEN_HEADER.into(),
                    vec![edge_cache.purge_token.clone()],
                )]),
                ..Matcher::default()
            }],
            handle: vec![edge_cache_purge_proxy(base, site)],
            terminal: true,
            ..Route::default()
        });
        routes.push(Route {
            matches: vec![Matcher {
                path: vec![purge_path.into(), format!("{purge_path}/*")],
                ..Matcher::default()
            }],
            handle: vec![Handler::StaticResponse {
                status_code: Some(404),
                abort: false,
                headers: BTreeMap::new(),
                body: None,
            }],
            terminal: true,
            ..Route::default()
        });
        routes.push(Route {
            handle: vec![edge_cache_varnish_proxy(base, site)],
            ..Route::default()
        });
        return routes;
    }
    let application = application_handler(base, state, site);
    let mut routes = Vec::new();
    if site.publication == Publication::Private {
        // A node can be a member or Router of several Clusters: each Cluster's sources may reach its sites.
        let union = |sources: fn(&orbit_proto::cluster::Config) -> &Vec<String>| {
            let mut all: Vec<String> = Vec::new();
            for source in state.clusters.values().flat_map(sources) {
                if !all.contains(source) {
                    all.push(source.clone());
                }
            }
            all
        };
        let member = union(|c| &c.member_sources);
        let router = union(|c| &c.router_sources);
        let direct = direct_clients(state, site);
        let mut sources = if !member.is_empty() {
            member.clone()
        } else if site.domain.ends_with(".prod") {
            router
        } else {
            Vec::new()
        };
        let own = || ["127.0.0.0/8".to_owned(), "::1".to_owned()];
        if !site.clients.is_empty() {
            routes.push(own_networks(site, &member, direct));
        } else if let Some(direct) = direct {
            // Router-only proxy trust stays with `member_sources`: direct clients only pass this matcher on their own
            // connection address and never in `trusted_proxies`.
            for client in direct {
                if !sources.contains(&client) {
                    sources.push(client);
                }
            }
            sources.extend(own());
            routes.push(refuse_direct(vec![Matcher {
                remote_ip: Some(RemoteIp { ranges: sources }),
                ..Matcher::default()
            }]));
        } else if !sources.is_empty() {
            // The release switch probes the same HTTPS site from its own node.
            sources.extend(own());
            routes.push(refuse_sources(sources, Some(421)));
        }
    }
    if let Some(check) = state.ingress_checks.get(&site.id) {
        routes.push(ingress_check_route(*check));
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

/// The loopback origin route Varnish dials for an edge-cached public Route.
fn edge_cache_origin_route(base: &Base, state: &State, site: &Site) -> Route {
    Route {
        id: Some(origin_route_id(site.id)),
        matches: vec![host(&site.domain)],
        handle: vec![application_handler(base, state, site)],
        terminal: true,
        ..Route::default()
    }
}

fn ingress_check_route(check: uuid::Uuid) -> Route {
    Route {
        matches: vec![Matcher {
            path: vec![format!("{}/*", ingress_check_path(check))],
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
    }
}

fn application_handler(base: &Base, state: &State, site: &Site) -> Handler {
    match upstream(state, site) {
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
    }
}

/// Forwards an authenticated `POST /_orbit/edge-cache/purge` to loopback Varnish as a domain-scoped `PURGE`.
fn edge_cache_purge_proxy(base: &Base, site: &Site) -> Handler {
    let mut transport = transport(false, false);
    transport.response_header_timeout = Some(10_000_000_000);
    Handler::ReverseProxy(Box::new(ReverseProxy {
        upstreams: vec![Upstream {
            dial: format!("127.0.0.1:{}", base.varnish_port),
        }],
        transport: Some(transport),
        headers: Some(ProxyHeaders {
            request: HeaderOperations {
                set: BTreeMap::from([
                    ("Host".into(), vec![site.domain.clone()]),
                    (
                        orbit_proto::ingress::EDGE_CACHE_INTERNAL_PURGE_HEADER.into(),
                        vec!["1".into()],
                    ),
                    (
                        orbit_proto::ingress::EDGE_CACHE_SITE_HEADER.into(),
                        vec![site.domain.clone()],
                    ),
                ]),
                delete: vec![
                    orbit_proto::ingress::EDGE_CACHE_PURGE_TOKEN_HEADER.into(),
                    orbit_proto::ingress::FORWARDED_PEER_HEADER.into(),
                    "X-Orbit-Forwarded-Proto".into(),
                ],
            },
        }),
        rewrite: Some(ProxyRewrite {
            method: "PURGE".into(),
            uri: "/".into(),
        }),
        ..ReverseProxy::default()
    }))
}

/// Proxies public traffic for an edge-cached Route to loopback Varnish, stripping any internal purge headers.
fn edge_cache_varnish_proxy(base: &Base, site: &Site) -> Handler {
    Handler::ReverseProxy(Box::new(ReverseProxy {
        upstreams: vec![Upstream {
            dial: format!("127.0.0.1:{}", base.varnish_port),
        }],
        transport: Some(transport(false, true)),
        flush_interval: Some(-1),
        headers: Some(ProxyHeaders {
            request: HeaderOperations {
                set: BTreeMap::from([("Host".into(), vec![site.domain.clone()])]),
                delete: vec![
                    orbit_proto::ingress::EDGE_CACHE_INTERNAL_PURGE_HEADER.into(),
                    orbit_proto::ingress::EDGE_CACHE_SITE_HEADER.into(),
                    orbit_proto::ingress::EDGE_CACHE_PURGE_TOKEN_HEADER.into(),
                    orbit_proto::ingress::FORWARDED_PEER_HEADER.into(),
                    "X-Orbit-Forwarded-Proto".into(),
                ],
            },
        }),
        ..ReverseProxy::default()
    }))
}

/// Caddy's forward_auth expansion. Only a successful check continues to the application proxy.
fn authorize(auth: &orbit_proto::ingress::Authorization) -> Handler {
    let dial = Dial::http(auth.hub.to_string());
    let mut transport = transport(dial.tls, false);
    transport.response_header_timeout = Some(3_000_000_000);
    Handler::ReverseProxy(Box::new(ReverseProxy {
        upstreams: vec![Upstream { dial: dial.address }],
        transport: Some(transport),
        headers: Some(ProxyHeaders {
            request: HeaderOperations {
                set: BTreeMap::from([
                    ("Host".into(), vec![auth.hub.to_string()]),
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
        .find(|proxy| proxy.domain == host)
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
    let mut transport = transport(dial.tls, true);
    let mut dial_address = dial.address.clone();
    let server_name = restricted.map(|policy| policy.tls_server_name.as_str());
    let mut request = HeaderOperations {
        set: BTreeMap::new(),
        delete: vec![
            orbit_proto::ingress::FORWARDED_PEER_HEADER.into(),
            "X-Orbit-Forwarded-Proto".into(),
        ],
    };
    // Carry Varnish's marker from the loopback origin listener to a sleeping release only.
    let waking = site
        .release
        .is_some_and(|id| state.sleeping.contains_key(&id));
    let to_origin = site.edge_cache.is_some() && dial.production_host().is_some();
    let to_waker = waking && site.publication == Publication::Private;
    if (site.release.is_some() || site.edge_cache.is_some() || dial.production_host().is_some())
        && !to_origin
        && !to_waker
    {
        request
            .delete
            .push(orbit_proto::ingress::EDGE_REFRESH_HEADER.into());
    }
    if let Some(name) = server_name.or_else(|| dial.production_host()) {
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
        request.set.insert("Host".into(), vec![name.into()]);
        if restricted.is_some() {
            // The stack's proxy sees this node as its peer. Carry the visitor IP resolved here.
            request
                .set
                .insert("X-Plausible-IP".into(), vec![CLIENT_IP.into()]);
            request
                .delete
                .extend(["CF-Connecting-IP", "B-Forwarded-For", "Forwarded"].map(str::to_owned));
        }
    } else if site.publication == Publication::Private && dial.is_tls_ip() {
        // Private HTTPS proxy to an IP literal (e.g. a WireGuard peer) uses the Route's domain
        // as Host and TLS SNI while validating against the host's trusted root store.
        transport.tls = Some(TransportTls {
            server_name: Some(site.domain.clone()),
            ca: None,
        });
        request.set.insert("Host".into(), vec![site.domain.clone()]);
    }
    if site.edge_cache.is_some() {
        request
            .set
            .insert("X-Forwarded-Host".into(), vec![site.domain.clone()]);
        request
            .set
            .insert("X-Forwarded-Proto".into(), vec!["https".into()]);
        request.delete.extend(
            [
                "X-Orbit-Cache-Host",
                orbit_proto::ingress::EDGE_CACHE_INTERNAL_PURGE_HEADER,
                orbit_proto::ingress::EDGE_CACHE_SITE_HEADER,
                orbit_proto::ingress::EDGE_CACHE_PURGE_TOKEN_HEADER,
            ]
            .into_iter()
            .map(str::to_owned),
        );
    }
    Handler::ReverseProxy(Box::new(ReverseProxy {
        upstreams: vec![Upstream { dial: dial_address }],
        transport: Some(transport),
        flush_interval: Some(-1),
        headers: Some(ProxyHeaders { request }),
        ..ReverseProxy::default()
    }))
}

fn transport(tls: bool, long: bool) -> Transport {
    Transport {
        protocol: "http".into(),
        network_proxy: NetworkProxy {
            from: "none".into(),
        },
        read_timeout: long.then_some(HOUR),
        response_header_timeout: long.then_some(HOUR),
        tls: tls.then(TransportTls::default),
        keep_alive: None,
    }
}

/// Reverb's listener for Instances: the Hub's host name on the listener's addresses, `/internal/*` refused because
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
                            transport: Some(transport(false, false)),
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
    }
}

#[cfg(test)]
mod tests;
