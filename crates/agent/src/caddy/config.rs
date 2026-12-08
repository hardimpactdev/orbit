//! The part of Caddy's native JSON configuration Orbit writes, as typed structs. Only what the node's Caddy needs is
//! modelled; every field Orbit leaves unset is left out of the JSON, so Caddy applies its own default.
//!
//! Each Route's top-level route carries `@id` `route-<id>` (and its loopback HTTP twin `route-<id>-http`), so the admin
//! API addresses it as `/id/route-<id>` without knowing where it sits in the server's route list.

use std::collections::BTreeMap;

use serde::Serialize;

/// The whole configuration `POST /load` takes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Config {
    pub admin: Admin,
    pub logging: Logging,
    pub storage: Storage,
    pub apps: Apps,
}

/// Caddy's admin endpoint: a Unix socket only. Caddy saves every loaded configuration (`persist`) so `caddy run
/// --resume` starts from the last one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Admin {
    pub listen: String,
    pub config: AdminConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AdminConfig {
    pub persist: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Storage {
    pub module: &'static str,
    pub root: String,
}

/// Named logs: `default` drops access logs. An Instance's last visit comes from Caddy's request counters instead.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Logging {
    pub logs: BTreeMap<String, Log>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Log {
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Apps {
    pub http: Http,
    pub tls: Tls,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pki: Option<Pki>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Http {
    pub http_port: u16,
    pub https_port: u16,
    pub servers: BTreeMap<String, Server>,
    pub metrics: Metrics,
}

/// Caddy's request metrics, served on the admin socket at `GET /metrics`. `per_host` labels every series with the
/// request's host, so the agent counts each site's requests (`caddy_http_requests_total{host="..."}`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Metrics {
    pub per_host: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Server {
    pub listen: Vec<String>,
    pub routes: Vec<Route>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tls_connection_policies: Vec<ConnectionPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted_proxies: Option<TrustedProxies>,
}

/// Forwarded headers are trusted from these sources only.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrustedProxies {
    pub source: &'static str,
    pub ranges: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConnectionPolicy {
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub matches: Option<ConnectionMatch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificate_selection: Option<CertificateSelection>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConnectionMatch {
    pub sni: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CertificateSelection {
    pub any_tag: Vec<String>,
}

/// One route: its matchers and handlers. `@id` names the Route's top-level routes.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Route {
    #[serde(rename = "@id", skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(rename = "match", skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<Matcher>,
    pub handle: Vec<Handler>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub terminal: bool,
}

/// A matcher set: every set field must match.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Matcher {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub host: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub header: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_ip: Option<RemoteIp>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not: Vec<Matcher>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RemoteIp {
    pub ranges: Vec<String>,
}

/// The handlers Orbit uses.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "handler", rename_all = "snake_case")]
pub enum Handler {
    Subroute {
        routes: Vec<Route>,
    },
    ReverseProxy(Box<ReverseProxy>),
    StaticResponse {
        status_code: u16,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<String>,
    },
    /// Sets variables; Orbit sets the file server's `root`.
    Vars {
        root: String,
    },
    Headers {
        response: HeaderOps,
    },
    Rewrite {
        uri: String,
    },
    FileServer {},
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HeaderOps {
    pub set: BTreeMap<String, Vec<String>>,
}

/// `reverse_proxy`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ReverseProxy {
    pub upstreams: Vec<Upstream>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<Transport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flush_interval: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Upstream {
    pub dial: String,
}

/// The HTTP transport. `network_proxy` `none` keeps every upstream request off any `HTTP_PROXY` the node's
/// environment names: upstreams are the node's containers, its own ports or fleet addresses, never the internet.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Transport {
    pub protocol: &'static str,
    pub network_proxy: NetworkProxy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_timeout: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_header_timeout: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<TransportTls>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NetworkProxy {
    pub from: &'static str,
}

/// TLS to the upstream, with the system's trust.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TransportTls {}

/// The TLS app: certificates loaded from files, the names to manage, and who issues them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tls {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificates: Option<Certificates>,
    pub automation: Automation,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Certificates {
    pub load_files: Vec<LoadedFile>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoadedFile {
    pub certificate: String,
    pub key: String,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Automation {
    pub policies: Vec<Policy>,
}

/// Who issues certificates for `subjects`. No issuers means Caddy's public ACME issuers (Let's Encrypt, then ZeroSSL).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Policy {
    pub subjects: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issuers: Vec<Issuer>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "module", rename_all = "snake_case")]
pub enum Issuer {
    /// A certificate authority of the PKI app.
    Internal { ca: String },
}

/// The PKI app: the certificate authority behind private Routes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Pki {
    pub certificate_authorities: BTreeMap<String, CertificateAuthority>,
}

/// One certificate authority. Without `root` and `intermediate`, Caddy makes and keeps its own in its storage.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CertificateAuthority {
    pub name: &'static str,
    /// Caddy never writes the root into the host's trust store: nodes and containers trust it through Orbit.
    pub install_trust: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<KeyPair>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intermediate: Option<KeyPair>,
}

/// A certificate and its key, as PEM files Caddy reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct KeyPair {
    pub certificate: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key: Option<String>,
    #[serde(default = "pem_file")]
    pub format: String,
}

fn pem_file() -> String {
    "pem_file".to_owned()
}
