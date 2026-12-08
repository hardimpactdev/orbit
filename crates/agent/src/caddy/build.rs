//! Builds the node's whole Caddy configuration from the agent's [`State`] and the node's settings ([`Base`]): the
//! Gateway's sites, merged with what only the agent knows (each production Instance's live release, each sleeping
//! Instance's swapped upstream), the websocket role's servers and the certificate authority of private sites.
//!
//! The merge rule: a site's upstream is, in order, the sleeping Instance's swapped upstream, the production Instance's
//! live release (a 503 answer before its first release), or the URL the Gateway sent. A full load from the Gateway only
//! replaces the sites, so it never undoes a sleeping swap or a release switch.
//!
//! A live release's address never enters the configuration: the site dials `{file.<production>/<id>/upstream}`, which
//! Caddy reads on each request, and a release switch replaces that file. So a switch needs no reload, and no request
//! is dropped: every reload of Caddy 2.11 closes connections the old servers accepted but had not read yet.

use std::collections::BTreeMap;

use super::config::{
    Admin, AdminConfig, Apps, Automation, CertificateAuthority, CertificateSelection, Certificates,
    Config, ConnectionPolicy, FileMatch, FileWriter, Handler, HeaderOps, Http, Issuer, LoadedFile,
    Log, Logging, Matcher, NetworkProxy, Pki, Policy, ProxyRewrite, RemoteIp, RequestHeaders,
    ResponseHandler, ReverseProxy, Route, Server, ServerLogs, StatusMatch, Storage, Tls, Transport,
    TransportTls, TrustedProxies, Upstream,
};
use super::site::{Dial, Publication, Site};
use super::state::{Authority, Listener, Registry, State};

/// The server of the node's sites on the HTTPS port.
pub const SITES: &str = "orbit";
/// Loopback HTTP for private sites when Caddy runs behind another web server on the same host.
pub const LOOPBACK_HTTP: &str = "orbit_http";
/// Reverb's listener for Instances (websocket role).
pub const WEBSOCKET: &str = "websocket";
/// Reverb's registry endpoint on loopback (websocket role).
pub const WEBSOCKET_REGISTRY: &str = "websocket_registry";
/// The certificate authority of private sites: the node's intermediate under the Fleet Root CA.
pub const AUTHORITY: &str = "orbit";
/// The tag of the registry endpoint's certificate.
const REGISTRY_TAG: &str = "orbit-websocket-registry";
/// One hour in nanoseconds, Caddy's duration unit.
const HOUR: u64 = 3_600_000_000_000;
/// The answer of a production Route before its first release.
const UNAVAILABLE: &str = "Orbit Route unavailable";

/// What the configuration takes from the node's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    /// Caddy's admin socket.
    pub admin_socket: String,
    /// Caddy's storage folder: certificates, the local authority, the autosaved configuration's parent.
    pub storage: String,
    pub http_port: u16,
    pub https_port: u16,
    /// The folder of the Instances' asleep markers and access logs.
    pub hibernation: String,
    /// The folder of the production Instances' files; `<id>/upstream` holds the live release's address.
    pub production: String,
    /// The Fleet Root CA and the node's intermediate, as files Caddy reads. Without them Caddy makes its own
    /// [`AUTHORITY`].
    pub authority: Option<Authority>,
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

    let mut servers = BTreeMap::new();
    let mut logs = BTreeMap::from([(
        "default".to_owned(),
        Log {
            writer: None,
            include: Vec::new(),
            exclude: vec!["http.log.access".to_owned()],
        },
    )]);
    let mut https = Vec::new();
    let mut loopback = Vec::new();
    let mut loggers = BTreeMap::new();
    let mut private = Vec::new();
    let mut public = Vec::new();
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
        if let Some(wake) = &site.wake {
            let name = access_logger(wake.instance_id);
            loggers.insert(site.domain.clone(), vec![name.clone()]);
            logs.insert(
                name.clone(),
                Log {
                    writer: Some(FileWriter {
                        output: "file",
                        filename: format!(
                            "{}/app-instance-{}.log",
                            base.hibernation, wake.instance_id
                        ),
                        roll_size_mb: 1,
                        roll_keep: 1,
                    }),
                    include: vec![format!("http.log.access.{name}")],
                    exclude: Vec::new(),
                },
            );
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
                    status_code: 301,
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
    let trusted = base.behind_front().then(|| TrustedProxies {
        source: "static",
        ranges: vec!["127.0.0.1/32".into(), "::1/128".into()],
    });
    let server_logs = (!loggers.is_empty()).then(|| ServerLogs {
        logger_names: loggers.clone(),
        skip_unmapped_hosts: true,
    });
    servers.insert(
        SITES.to_owned(),
        Server {
            listen: vec![format!(":{}", base.https_port)],
            routes: https,
            tls_connection_policies: Vec::new(),
            trusted_proxies: trusted.clone(),
            logs: server_logs.clone(),
        },
    );
    if !loopback.is_empty() {
        servers.insert(
            LOOPBACK_HTTP.to_owned(),
            Server {
                listen: vec![format!(":{}", base.http_port)],
                routes: loopback,
                tls_connection_policies: Vec::new(),
                trusted_proxies: trusted,
                logs: server_logs,
            },
        );
    }

    let mut load_files = Vec::new();
    if let Some(listener) = &state.websocket.listener {
        private.push(listener.hostname.clone());
        servers.insert(WEBSOCKET.to_owned(), listener_server(listener));
    }
    if let Some(registry) = &state.websocket.registry {
        load_files.push(LoadedFile {
            certificate: registry.certificate.clone(),
            key: registry.key.clone(),
            tags: vec![REGISTRY_TAG.to_owned()],
        });
        servers.insert(WEBSOCKET_REGISTRY.to_owned(), registry_server(registry));
    }

    // Public names first: a private wildcard never takes a public name it covers.
    let mut policies = Vec::new();
    if !public.is_empty() {
        policies.push(Policy {
            subjects: public,
            issuers: Vec::new(),
        });
    }
    if !private.is_empty() {
        policies.push(Policy {
            subjects: private,
            issuers: vec![Issuer::Internal {
                ca: AUTHORITY.to_owned(),
            }],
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
            },
            tls: Tls {
                certificates: (!load_files.is_empty()).then_some(Certificates { load_files }),
                automation: Automation { policies },
            },
            pki: Some(Pki {
                certificate_authorities: BTreeMap::from([(
                    AUTHORITY.to_owned(),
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

/// The file that holds production Instance `instance_id`'s live release address, which Caddy reads on each request.
pub fn release_file(base: &Base, instance_id: u64) -> String {
    format!("{}/{instance_id}/upstream", base.production)
}

/// The name of an Instance's access logger.
fn access_logger(instance_id: u64) -> String {
    format!("app-instance-{instance_id}")
}

fn host(domain: &str) -> Matcher {
    Matcher {
        host: vec![domain.to_owned()],
        ..Matcher::default()
    }
}

/// Where `site`'s visits go after the merge rule.
pub fn upstream(base: &Base, state: &State, site: &Site) -> Option<Dial> {
    if let Some(swapped) = site.instance().and_then(|id| state.sleeping.get(&id)) {
        return Some(swapped.clone());
    }
    match (site.release, &site.upstream) {
        (Some(id), _) => state
            .releases
            .contains_key(&id)
            .then(|| Dial::http(format!("{{file.{}}}", release_file(base, id)))),
        (None, Some(url)) => Dial::from_url(url).ok(),
        (None, None) => None,
    }
}

/// The routes inside a site's subroute: the application (a proxy, or a 503 before a first release) and the wake handler
/// around it. A development container's FrankenPHP proxies `/__orbit/vite` itself.
fn site_routes(base: &Base, state: &State, site: &Site) -> Vec<Route> {
    let application = match upstream(base, state, site) {
        Some(dial) => proxy(&dial),
        None => Handler::StaticResponse {
            status_code: 503,
            headers: BTreeMap::new(),
            body: Some(UNAVAILABLE.to_owned()),
        },
    };
    let routed = application;
    let Some(wake) = &site.wake else {
        return vec![Route {
            handle: vec![routed],
            ..Route::default()
        }];
    };
    let probe = Matcher {
        header: BTreeMap::from([("X-Orbit-Probe".to_owned(), vec!["1".to_owned()])]),
        ..Matcher::default()
    };
    let asleep = Matcher {
        file: Some(FileMatch {
            root: base.hibernation.clone(),
            try_files: vec![format!("/app-instance-{}.asleep", wake.instance_id)],
        }),
        not: vec![probe.clone()],
        ..Matcher::default()
    };
    let skip = || Handler::Vars {
        log_skip: Some(true),
        root: None,
    };
    let origin = Dial::from_url(&wake.activation_origin)
        .unwrap_or_else(|_| Dial::http(wake.activation_origin.clone()));
    let mut request = BTreeMap::from([
        (
            "X-Forwarded-Method".to_owned(),
            vec!["{http.request.method}".to_owned()],
        ),
        (
            "X-Forwarded-Uri".to_owned(),
            vec!["{http.request.uri}".to_owned()],
        ),
    ]);
    if let Some(h) = &wake.activation_host {
        request.insert("Host".to_owned(), vec![h.clone()]);
    }
    let activation = Handler::ReverseProxy(Box::new(ReverseProxy {
        upstreams: vec![Upstream {
            dial: origin.address.clone(),
        }],
        transport: Some(transport(&origin, false)),
        headers: Some(RequestHeaders {
            request: HeaderOps { set: request },
        }),
        rewrite: Some(ProxyRewrite {
            method: "GET",
            uri: format!("{}/{}", orbit_power::ACTIVATION_PATH, wake.instance_id),
        }),
        handle_response: vec![ResponseHandler {
            matches: StatusMatch {
                status_code: vec![2],
            },
            routes: vec![Route {
                handle: vec![Handler::Vars {
                    log_skip: None,
                    root: None,
                }],
                ..Route::default()
            }],
        }],
        ..ReverseProxy::default()
    }));
    vec![
        Route {
            matches: vec![probe],
            handle: vec![skip()],
            ..Route::default()
        },
        Route {
            matches: vec![asleep.clone()],
            handle: vec![skip()],
            ..Route::default()
        },
        Route {
            handle: vec![Handler::Subroute {
                routes: vec![
                    Route {
                        matches: vec![asleep],
                        handle: vec![activation],
                        ..Route::default()
                    },
                    Route {
                        handle: vec![routed],
                        ..Route::default()
                    },
                ],
            }],
            ..Route::default()
        },
    ]
}

/// The streaming proxy every site uses: no buffering and long requests allowed.
fn proxy(dial: &Dial) -> Handler {
    Handler::ReverseProxy(Box::new(ReverseProxy {
        upstreams: vec![Upstream {
            dial: dial.address.clone(),
        }],
        transport: Some(transport(dial, true)),
        flush_interval: Some(-1),
        ..ReverseProxy::default()
    }))
}

fn transport(dial: &Dial, long: bool) -> Transport {
    Transport {
        protocol: "http",
        network_proxy: NetworkProxy { from: "none" },
        read_timeout: long.then_some(HOUR),
        response_header_timeout: long.then_some(HOUR),
        tls: dial.tls.then_some(TransportTls {}),
    }
}

/// Reverb's listener for Instances: the Gateway's host name on the listener's addresses, `/internal/*` refused because
/// the agent reaches Reverb's internal endpoints directly on loopback.
fn listener_server(listener: &Listener) -> Server {
    let group = || Some("websocket".to_owned());
    Server {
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
                            status_code: 403,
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
        tls_connection_policies: Vec::new(),
        trusted_proxies: None,
        logs: None,
    }
}

/// Reverb's registry endpoint on loopback: with the registry token, `GET /websocket-registry` serves the snapshot the
/// agent writes and `/websocket-registry/processes/*` goes to the agent's runtime socket. Caddy reads the token from
/// its environment (the websocket role's drop-in), so it never enters the configuration.
fn registry_server(registry: &Registry) -> Server {
    let group = || Some("registry".to_owned());
    let set = |name: &str, value: &str| Handler::Headers {
        response: HeaderOps {
            set: BTreeMap::from([(name.to_owned(), vec![value.to_owned()])]),
        },
    };
    let authorized = vec![
        Route {
            group: group(),
            matches: vec![Matcher {
                path: vec!["/websocket-registry".into()],
                ..Matcher::default()
            }],
            handle: vec![Handler::Subroute {
                routes: vec![Route {
                    handle: vec![
                        Handler::Vars {
                            log_skip: None,
                            root: Some(registry.root.clone()),
                        },
                        set("Content-Type", "application/json"),
                        set("Cache-Control", "no-store"),
                        Handler::Rewrite {
                            uri: "/snapshot.json".into(),
                        },
                        Handler::FileServer {},
                    ],
                    ..Route::default()
                }],
            }],
            ..Route::default()
        },
        Route {
            group: group(),
            matches: vec![Matcher {
                path: vec!["/websocket-registry/processes/*".into()],
                ..Matcher::default()
            }],
            handle: vec![Handler::ReverseProxy(Box::new(ReverseProxy {
                upstreams: vec![Upstream {
                    dial: format!("unix/{}", registry.runtime_socket),
                }],
                ..ReverseProxy::default()
            }))],
            ..Route::default()
        },
        Route {
            handle: vec![Handler::StaticResponse {
                status_code: 404,
                headers: BTreeMap::new(),
                body: None,
            }],
            ..Route::default()
        },
    ];
    Server {
        listen: vec![format!("127.0.0.1:{}", registry.port)],
        routes: vec![
            Route {
                matches: vec![Matcher {
                    header: BTreeMap::from([(
                        "Authorization".to_owned(),
                        vec!["Bearer {env.REVERB_REGISTRY_TOKEN}".to_owned()],
                    )]),
                    ..Matcher::default()
                }],
                handle: vec![Handler::Subroute { routes: authorized }],
                terminal: true,
                ..Route::default()
            },
            Route {
                handle: vec![Handler::StaticResponse {
                    status_code: 403,
                    headers: BTreeMap::new(),
                    body: None,
                }],
                ..Route::default()
            },
        ],
        tls_connection_policies: vec![ConnectionPolicy {
            matches: None,
            certificate_selection: Some(CertificateSelection {
                any_tag: vec![REGISTRY_TAG.to_owned()],
            }),
        }],
        trusted_proxies: None,
        logs: None,
    }
}

#[cfg(test)]
mod tests;
