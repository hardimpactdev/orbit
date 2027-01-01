//! The part of Caddy's native JSON configuration Orbit writes, as typed structs. Only what the node's Caddy needs is
//! modelled; every field Orbit leaves unset is left out of the JSON, so Caddy applies its own default.
//!
//! Each Route's top-level route carries `@id` `route-<id>` (and its loopback HTTP twin `route-<id>-http`), so the admin
//! API addresses it as `/id/route-<id>` without knowing where it sits in the server's route list.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automatic_https: Option<AutomaticHttps>,
    pub routes: Vec<Route>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted_proxies: Option<TrustedProxies>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted_proxies_strict: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AutomaticHttps {
    pub disable: bool,
}

/// Forwarded headers are trusted from these sources only.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrustedProxies {
    pub source: &'static str,
    pub ranges: Vec<String>,
}

/// One route: its matchers and handlers. `@id` names the Route's top-level routes.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Route {
    #[serde(rename = "@id", skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(rename = "match", default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<Matcher>,
    pub handle: Vec<Handler>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal: bool,
}

/// A matcher set: every set field must match.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Matcher {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub method: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub header: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_ip: Option<RemoteIp>,
    /// The visitor's address as Caddy resolves it: the connection's own, or the one a trusted proxy forwarded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<RemoteIp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not: Vec<Matcher>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteIp {
    pub ranges: Vec<String>,
}

/// The handlers Orbit uses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "handler", rename_all = "snake_case")]
pub enum Handler {
    /// An empty vars handler continues to the original request's next handler.
    Vars {},
    Metrics {},
    Rewrite {
        uri: String,
    },
    Subroute {
        routes: Vec<Route>,
    },
    ReverseProxy(Box<ReverseProxy>),
    StaticResponse {
        #[serde(skip_serializing_if = "Option::is_none")]
        status_code: Option<u16>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        abort: bool,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<String>,
    },
}

/// `reverse_proxy`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ReverseProxy {
    pub upstreams: Vec<Upstream>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<Transport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flush_interval: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<ProxyHeaders>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewrite: Option<ProxyRewrite>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub handle_response: Vec<ProxyResponse>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProxyRewrite {
    pub method: String,
    pub uri: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProxyResponse {
    #[serde(rename = "match")]
    pub matches: ResponseMatcher,
    pub routes: Vec<Route>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseMatcher {
    /// A single-digit number matches an entire HTTP status class.
    pub status_code: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProxyHeaders {
    pub request: HeaderOperations,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeaderOperations {
    pub set: BTreeMap<String, Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub delete: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upstream {
    pub dial: String,
}

/// The HTTP transport. `network_proxy` `none` keeps every upstream request off any `HTTP_PROXY` the node's
/// environment names: upstreams are the node's containers, its own ports or fleet addresses, never the internet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transport {
    pub protocol: String,
    pub network_proxy: NetworkProxy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_timeout: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_header_timeout: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<TransportTls>,
    #[serde(rename = "keep_alive", skip_serializing_if = "Option::is_none")]
    pub keep_alive: Option<KeepAlive>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetworkProxy {
    pub from: String,
}

/// TLS to the upstream, using the system trust store or the configured CA pool.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TransportTls {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca: Option<FileCaPool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileCaPool {
    pub provider: String,
    pub pem_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeepAlive {
    pub enabled: bool,
}

/// The TLS app's managed certificates and their issuers.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tls {
    pub automation: Automation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificates: Option<Certificates>,
}

/// Certificates Caddy presents as they are. It neither obtains nor renews one for a name they cover.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Certificates {
    pub load_pem: Vec<LoadedCertificate>,
}

#[derive(Clone, PartialEq, Serialize)]
pub struct LoadedCertificate {
    pub certificate: String,
    pub key: zeroize::Zeroizing<String>,
}

impl std::fmt::Debug for LoadedCertificate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedCertificate").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Automation {
    pub policies: Vec<Policy>,
}

/// Who issues certificates for `subjects`. Caddy only obtains certificates for the listed names, never on demand.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Policy {
    pub subjects: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issuers: Vec<Issuer>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "module", rename_all = "snake_case")]
pub enum Issuer {
    /// An ACME issuer at the specified directory.
    Acme { ca: &'static str },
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
