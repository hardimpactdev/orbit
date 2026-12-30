//! Private agent assets use a stable Tool pin, with a short-lived URL minted for each order.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac as _};
use orbit_proto::server_binary::Server;
use reqwest::Url;
use serde::Deserialize;
use sha2::Sha256;

use crate::db::tools::Release;

pub const DOWNLOAD_ROUTE: &str = "/hub/agent-assets/{commit}/download";
/// Error code returned when a verified retained signed Darwin agent asset is not ready
/// (missing, not retained, or failed integrity verification).
pub const DARWIN_ASSET_NOT_READY: &str = "hub.agent_asset_not_ready";
/// Error code of a `hub.release` whose binary GitHub or the network would not deliver. Nothing was switched and the
/// build itself was not judged, so automation tries again instead of pausing.
pub const HUB_DOWNLOAD_UNAVAILABLE: &str = "hub.release_download_unavailable";
/// Release `source` path for a signed `Orbit Agent.app` `.zip` archive delivered to macOS nodes.
pub const DARWIN_APP_BUNDLE_SOURCE: &str = "Orbit Agent.app/Contents/MacOS/orbit-agent";
const PATH: &str = "/api/v1/hub/agent-assets/";
// Agent installations run last in tool.converge, which allows up to 30 minutes.
const TTL_SECS: i64 = 35 * 60;

/// Confirmed signed Darwin Agent pin metadata bound to a retained Hub signing artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDarwinPin {
    pub commit: String,
    pub release: Release,
    pub archive_bytes: u64,
    pub binary_sha256: String,
    pub binary_bytes: u64,
}

impl VerifiedDarwinPin {
    /// Whether this Darwin Agent pin delivers a signed `Orbit Agent.app` `.zip` bundle
    /// rather than a legacy standalone `.tar.gz` binary.
    #[must_use]
    pub fn is_app_bundle(&self) -> bool {
        self.release.source == DARWIN_APP_BUNDLE_SOURCE
    }
}

/// A build target for a published Orbit binary.
///
/// Linux `x86_64` is the default: its URLs, grants and stored pins carry no platform.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize)]
pub enum Platform {
    #[default]
    #[serde(rename = "linux-x86_64")]
    LinuxX86_64,
    #[serde(rename = "linux-aarch64")]
    LinuxAarch64,
    #[serde(rename = "darwin-arm64")]
    DarwinArm64,
}

impl Platform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "linux-x86_64",
            Self::LinuxAarch64 => "linux-aarch64",
            Self::DarwinArm64 => "darwin-arm64",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "linux-x86_64" => Some(Self::LinuxX86_64),
            "linux-aarch64" => Some(Self::LinuxAarch64),
            "darwin-arm64" => Some(Self::DarwinArm64),
            _ => None,
        }
    }

    /// Whether this target is a Linux Orbit Agent build.
    pub const fn is_linux(self) -> bool {
        matches!(self, Self::LinuxX86_64 | Self::LinuxAarch64)
    }

    /// The agent build a Node runs, by its recorded `platform` and Linux architecture.
    pub fn for_node(node: &crate::db::Node) -> Option<Self> {
        match node.platform.as_str() {
            "linux" if node.is_linux_arm64() => Some(Self::LinuxAarch64),
            "linux" => Some(Self::LinuxX86_64),
            "macos" => Some(Self::DarwinArm64),
            _ => None,
        }
    }

    fn query(self) -> Option<&'static str> {
        (self != Self::default()).then(|| self.as_str())
    }
}

/// The published binary an agent-asset download serves. The agent is the default: its URLs, grants and Tool pins
/// carry no `binary`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize)]
pub enum AssetBinary {
    #[default]
    #[serde(rename = "orbit-agent")]
    Agent,
    /// The standalone private DNS server for the `dns` role owner: a Linux binary, never a Tool pin.
    #[serde(rename = "orbit-dns")]
    Dns,
    /// The message bus for the `bus` role owner: a Linux binary, never a Tool pin.
    #[serde(rename = "orbit-bus")]
    Bus,
}

impl AssetBinary {
    /// The server it is, which one node runs. The agent is none.
    pub const fn server(self) -> Option<Server> {
        match self {
            Self::Agent => None,
            Self::Dns => Some(Server::Dns),
            Self::Bus => Some(Server::Bus),
        }
    }

    fn query(self) -> Option<&'static str> {
        self.server().map(Server::binary)
    }
}

impl From<Server> for AssetBinary {
    fn from(server: Server) -> Self {
        match server {
            Server::Dns => Self::Dns,
            Server::Bus => Self::Bus,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AssetOrigin(Url);

impl AssetOrigin {
    pub fn parse(origin: &str) -> anyhow::Result<Self> {
        let url = Url::parse(origin)?;
        anyhow::ensure!(
            url.scheme() == "https"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "ORBIT_HUB_RELEASE_URL must be an HTTPS origin"
        );
        Ok(Self(url))
    }

    pub fn configured() -> Option<Self> {
        laravel::config().get::<Self>().cloned()
    }

    /// The DNS name agents download from, if the origin names one rather than an address.
    pub fn domain(&self) -> Option<&str> {
        self.0.domain()
    }

    fn url(&self, commit: &str, platform: Platform) -> Url {
        let mut url = self.0.clone();
        url.set_path(&format!("{PATH}{commit}/download"));
        if let Some(platform) = platform.query() {
            url.query_pairs_mut().append_pair("platform", platform);
        }
        url
    }

    pub fn pin(&self, commit: &str, platform: Platform, digest: String) -> Release {
        self.pin_with_source(commit, platform, digest, "orbit-agent")
    }

    pub fn pin_with_source(
        &self,
        commit: &str,
        platform: Platform,
        digest: String,
        source: &str,
    ) -> Release {
        Release {
            url: self.url(commit, platform).into(),
            sha256: digest,
            source: source.into(),
            unit: None,
            manifest: None,
        }
    }

    /// Mints a short-lived download URL for the build of `server` at `commit`, bound to `node`: the only node that may
    /// fetch it. It is handed out per `node.converge` and never stored.
    pub fn sign_server(
        &self,
        server: Server,
        commit: &str,
        sha256: &str,
        node: &str,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(hex(commit, 40), "invalid {} commit", server.binary());
        let config = laravel::config();
        let key = config
            .app
            .key
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("missing APP_KEY"))?;
        let grant = Grant::issue(
            key,
            commit,
            server.into(),
            Platform::LinuxX86_64,
            Some(node),
            sha256,
            chrono::Utc::now().timestamp(),
        )?;
        let mut url = self.0.clone();
        url.set_path(&format!("{PATH}{commit}/download"));
        url.query_pairs_mut()
            .append_pair("binary", server.binary())
            .append_pair("node", node)
            .append_pair("expires", &grant.expires.to_string())
            .append_pair("sha256", &grant.sha256)
            .append_pair("signature", &grant.signature);
        Ok(url.into())
    }

    /// Whether `url` is at this origin, or at the same one under the Hub's other private name
    /// ([`crate::vpn_zone::HUB_NAMES`]): a pin stored before the Hub's name changed is still its own.
    fn serves(&self, url: &Url) -> bool {
        if url.origin() == self.0.origin() {
            return true;
        }
        let names = crate::vpn_zone::HUB_NAMES;
        self.domain().is_some_and(|own| names.contains(&own))
            && url.domain().is_some_and(|name| names.contains(&name))
            && url.scheme() == self.0.scheme()
            && url.port_or_known_default() == self.0.port_or_known_default()
    }

    /// The commit and platform of one of this origin's agent download URLs.
    fn asset<'a>(&self, url: &'a Url) -> Option<(&'a str, Platform)> {
        if !self.serves(url)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query_pairs().any(|(key, _)| key == "binary")
        {
            return None;
        }
        let sha = download_commit(url)?;
        let mut platforms = url.query_pairs().filter(|(key, _)| key == "platform");
        let platform = match (platforms.next(), platforms.next()) {
            (None, _) => Platform::default(),
            (Some((_, value)), None) => Platform::parse(&value)?,
            (Some(_), Some(_)) => return None,
        };
        Some((sha, platform))
    }

    /// Whether `url` is one of this origin's agent-asset downloads as a Tool pin stores it: no
    /// login or fragment, and at most one query parameter, a known `platform`.
    pub fn owns_pin(&self, url: &str) -> bool {
        self.pin_target(url).is_some()
    }

    /// Returns `(commit, platform)` when `url` is one of this origin's stored agent-asset pins:
    /// no login or fragment, and at most one query parameter, a known `platform`.
    pub fn pin_target(&self, url: &str) -> Option<(String, Platform)> {
        let parsed = Url::parse(url).ok()?;
        let valid_query = parsed.query().is_none_or(|query| {
            query
                .strip_prefix("platform=")
                .and_then(Platform::parse)
                .is_some()
        });
        if parsed.fragment().is_some() || !valid_query {
            return None;
        }
        let (commit, platform) = self.asset(&parsed)?;
        Some((commit.to_owned(), platform))
    }

    /// `release` as this origin pins it now: one of its own pins stored under the Hub's other private name gets
    /// this origin's URL. Any other release stays as it is.
    #[must_use]
    pub fn current_pin(&self, release: &Release) -> Release {
        let mut current = release.clone();
        if let Some((commit, platform)) = self.pin_target(&release.url) {
            current.url = self.url(&commit, platform).into();
        }
        current
    }

    /// Mints a short-lived signed download URL for `pin`.
    ///
    /// Linux `x86_64` grants keep their original wire format; Linux `aarch64` grants bind `platform`;
    /// Darwin grants bind `platform` and the target `node` into both the query string and HMAC signature.
    pub fn sign(&self, pin: &Release, node: &str) -> anyhow::Result<Release> {
        let mut release = pin.clone();
        let url = Url::parse(&pin.url)?;
        let (commit, platform) = self
            .asset(&url)
            .ok_or_else(|| anyhow::anyhow!("invalid agent asset URL"))?;
        let bound_node = match platform {
            Platform::LinuxX86_64 | Platform::LinuxAarch64 => None,
            Platform::DarwinArm64 => {
                anyhow::ensure!(
                    crate::api::valid_node_name(node),
                    "invalid target node for darwin agent asset grant"
                );
                Some(node)
            }
        };
        let config = laravel::config();
        let key = config
            .app
            .key
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("missing APP_KEY"))?;
        let grant = Grant::new(
            key,
            commit,
            platform,
            bound_node,
            &pin.sha256,
            chrono::Utc::now().timestamp(),
        )?;
        let mut url = self.url(commit, platform);
        {
            let mut pairs = url.query_pairs_mut();
            if let Some(bound_node) = &grant.node {
                pairs.append_pair("node", bound_node);
            }
            pairs
                .append_pair("expires", &grant.expires.to_string())
                .append_pair("sha256", &grant.sha256)
                .append_pair("signature", &grant.signature);
        }
        release.url = url.into();
        Ok(release)
    }
}

/// The commit a Hub agent-asset download URL names.
fn download_commit(url: &Url) -> Option<&str> {
    let sha = url.path().strip_prefix(PATH)?.strip_suffix("/download")?;
    hex(sha, 40).then_some(sha)
}

/// Whether `url` is an agent-asset download pin of the Hub's own configured origin.
pub fn is_own_pin_url(url: &str) -> bool {
    own_pin_target(url).is_some()
}

/// Returns `(commit, platform)` when `url` is an agent-asset download pin of the Hub's own
/// configured origin.
pub fn own_pin_target(url: &str) -> Option<(String, Platform)> {
    AssetOrigin::configured().and_then(|origin| origin.pin_target(url))
}

/// Keep signed URLs out of durable Tool state and mint a fresh grant at dispatch.
/// A stored pin keeps its platform, so a renewal signs for the same build and binds Darwin grants
/// to `node`.
/// URLs for external release providers continue through the existing Tool contract.
pub fn for_order(release: &Release, node: &str) -> anyhow::Result<Release> {
    if let Some(origin) = AssetOrigin::configured()
        && let Ok(url) = Url::parse(&release.url)
        && origin.asset(&url).is_some()
    {
        return origin.sign(release, node);
    }
    Ok(release.clone())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    #[serde(default)]
    pub binary: AssetBinary,
    #[serde(default)]
    pub platform: Platform,
    #[serde(default)]
    pub node: Option<String>,
    expires: i64,
    pub sha256: String,
    signature: String,
}

impl Grant {
    fn new(
        key: &str,
        commit: &str,
        platform: Platform,
        node: Option<&str>,
        sha256: &str,
        now: i64,
    ) -> anyhow::Result<Self> {
        Self::issue(key, commit, AssetBinary::Agent, platform, node, sha256, now)
    }

    fn issue(
        key: &str,
        commit: &str,
        binary: AssetBinary,
        platform: Platform,
        node: Option<&str>,
        sha256: &str,
        now: i64,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(hex(sha256, 64), "invalid agent asset checksum");
        if let Some(server) = binary.server() {
            anyhow::ensure!(
                platform == Platform::LinuxX86_64 && node.is_some_and(crate::api::valid_node_name),
                "an {} grant is for one Linux node",
                server.binary()
            );
        }
        if platform == Platform::DarwinArm64 {
            anyhow::ensure!(
                node.is_some_and(crate::api::valid_node_name),
                "darwin agent asset grant requires a valid node name"
            );
        } else if let Some(node) = node {
            anyhow::ensure!(
                crate::api::valid_node_name(node),
                "invalid node name in agent asset grant"
            );
        }
        let expires = now + TTL_SECS;
        let signature = URL_SAFE_NO_PAD.encode(
            mac(key, commit, binary, platform, node, sha256, expires)
                .finalize()
                .into_bytes(),
        );
        Ok(Self {
            binary,
            platform,
            node: node.map(str::to_owned),
            expires,
            sha256: sha256.into(),
            signature,
        })
    }

    pub fn valid_for_caller(&self, commit: &str, caller_node: &str) -> bool {
        let config = laravel::config();
        config
            .app
            .key
            .iter()
            .chain(&config.app.previous_keys)
            .any(|key| self.verify(key, commit, caller_node, chrono::Utc::now().timestamp()))
    }

    fn verify(&self, key: &str, commit: &str, caller_node: &str, now: i64) -> bool {
        let binary_ok = self.binary.server().is_none()
            || (self.platform == Platform::LinuxX86_64 && self.node.is_some());
        let node_ok = match (self.platform, self.node.as_deref()) {
            (Platform::DarwinArm64, Some(node)) => {
                crate::api::valid_node_name(node)
                    && crate::api::constant_time_eq(node.as_bytes(), caller_node.as_bytes())
            }
            (Platform::DarwinArm64, None) => false,
            (Platform::LinuxX86_64 | Platform::LinuxAarch64, Some(node)) => {
                crate::api::valid_node_name(node)
                    && crate::api::constant_time_eq(node.as_bytes(), caller_node.as_bytes())
            }
            (Platform::LinuxX86_64 | Platform::LinuxAarch64, None) => true,
        };
        binary_ok
            && node_ok
            && hex(commit, 40)
            && hex(&self.sha256, 64)
            && (now..=now + TTL_SECS).contains(&self.expires)
            && self.signature.len() == 43
            && URL_SAFE_NO_PAD.decode(&self.signature).is_ok_and(|tag| {
                mac(
                    key,
                    commit,
                    self.binary,
                    self.platform,
                    self.node.as_deref(),
                    &self.sha256,
                    self.expires,
                )
                .verify_slice(&tag)
                .is_ok()
            })
    }
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Linux agent grants without a node binding keep their original message; other binaries, platforms and
/// node-bound grants bind binary, platform and node too.
fn mac(
    key: &str,
    commit: &str,
    binary: AssetBinary,
    platform: Platform,
    node: Option<&str>,
    digest: &str,
    expires: i64,
) -> Hmac<Sha256> {
    let mut mac = Hmac::new_from_slice(key.as_bytes()).expect("HMAC permits keys of any length");
    mac.update(format!("orbit-agent-download\n{commit}\n{digest}\n{expires}").as_bytes());
    if let Some(platform) = platform.query() {
        mac.update(format!("\n{platform}").as_bytes());
    }
    if let Some(node) = node {
        mac.update(format!("\nnode={node}").as_bytes());
    }
    if let Some(binary) = binary.query() {
        mac.update(format!("\nbinary={binary}").as_bytes());
    }
    mac
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "test signing key";

    fn commit() -> String {
        "a".repeat(40)
    }

    #[test]
    fn download_grants_bind_commit_digest_and_expiration() {
        let commit = commit();
        let mut grant = Grant::new(
            KEY,
            &commit,
            Platform::LinuxX86_64,
            None,
            &"b".repeat(64),
            100,
        )
        .unwrap();
        assert!(grant.verify(KEY, &commit, "prod1", 100 + TTL_SECS));
        assert!(!grant.verify(KEY, &commit, "prod1", 101 + TTL_SECS));
        assert!(!grant.verify("wrong key", &commit, "prod1", 100));
        assert!(!grant.verify(KEY, &"c".repeat(40), "prod1", 100));
        grant.sha256 = "d".repeat(64);
        assert!(!grant.verify(KEY, &commit, "prod1", 100));
    }

    #[test]
    fn linux_grants_keep_their_original_signature() {
        let (commit, digest) = (commit(), "b".repeat(64));
        let grant = Grant::new(KEY, &commit, Platform::LinuxX86_64, None, &digest, 100).unwrap();
        let mut legacy = Hmac::<Sha256>::new_from_slice(KEY.as_bytes()).unwrap();
        legacy.update(
            format!(
                "orbit-agent-download\n{commit}\n{digest}\n{}",
                grant.expires
            )
            .as_bytes(),
        );
        assert_eq!(
            grant.signature,
            URL_SAFE_NO_PAD.encode(legacy.finalize().into_bytes())
        );
    }

    #[test]
    fn download_grants_bind_the_platform_and_node_for_darwin() {
        let commit = commit();
        assert!(
            Grant::new(
                KEY,
                &commit,
                Platform::DarwinArm64,
                None,
                &"b".repeat(64),
                100
            )
            .is_err()
        );
        let mut grant = Grant::new(
            KEY,
            &commit,
            Platform::DarwinArm64,
            Some("nick"),
            &"b".repeat(64),
            100,
        )
        .unwrap();
        assert!(grant.verify(KEY, &commit, "nick", 100));
        assert!(!grant.verify(KEY, &commit, "mini", 100));
        grant.node = None;
        assert!(!grant.verify(KEY, &commit, "nick", 100));
        grant.node = Some("nick".into());
        grant.platform = Platform::LinuxX86_64;
        assert!(!grant.verify(KEY, &commit, "nick", 100));
        let mut grant = Grant::new(
            KEY,
            &commit,
            Platform::LinuxX86_64,
            None,
            &"b".repeat(64),
            100,
        )
        .unwrap();
        grant.platform = Platform::DarwinArm64;
        assert!(!grant.verify(KEY, &commit, "nick", 100));
    }

    #[test]
    fn server_grants_bind_the_binary_and_one_linux_node() {
        let (commit, digest) = (commit(), "b".repeat(64));
        for (binary, other) in [
            (AssetBinary::Dns, AssetBinary::Bus),
            (AssetBinary::Bus, AssetBinary::Dns),
        ] {
            let issue =
                |platform, node| Grant::issue(KEY, &commit, binary, platform, node, &digest, 100);
            assert!(issue(Platform::LinuxX86_64, None).is_err());
            assert!(issue(Platform::LinuxAarch64, Some("hub")).is_err());
            assert!(issue(Platform::DarwinArm64, Some("hub")).is_err());
            let mut grant = issue(Platform::LinuxX86_64, Some("hub")).unwrap();
            assert!(grant.verify(KEY, &commit, "hub", 100));
            assert!(!grant.verify(KEY, &commit, "web", 100));
            // The signature names the binary: it opens neither another one nor an unbound download.
            for wrong in [AssetBinary::Agent, other] {
                grant.binary = wrong;
                assert!(!grant.verify(KEY, &commit, "hub", 100));
            }
            grant.binary = binary;
            grant.node = None;
            assert!(!grant.verify(KEY, &commit, "hub", 100));
            let mut agent = Grant::new(
                KEY,
                &commit,
                Platform::LinuxX86_64,
                Some("hub"),
                &digest,
                100,
            )
            .unwrap();
            agent.binary = binary;
            assert!(!agent.verify(KEY, &commit, "hub", 100));
        }
    }

    #[test]
    fn server_urls_are_never_agent_pins() {
        let origin = AssetOrigin::parse("https://gateway.orbit/").unwrap();
        for binary in ["orbit-dns", "orbit-bus"] {
            let url = format!(
                "https://gateway.orbit/api/v1/hub/agent-assets/{}/download?binary={binary}",
                commit()
            );
            assert!(origin.pin_target(&url).is_none());
            assert!(origin.asset(&Url::parse(&url).unwrap()).is_none());
        }
    }

    #[test]
    fn grants_parse_an_optional_platform_and_node() {
        let parse = |platform: Option<&str>, node: Option<&str>| {
            let mut query =
                serde_json::json!({"expires": 1, "sha256": "b".repeat(64), "signature": "x"});
            if let Some(platform) = platform {
                query["platform"] = platform.into();
            }
            if let Some(node) = node {
                query["node"] = node.into();
            }
            serde_json::from_value::<Grant>(query)
        };
        let linux = parse(None, None).unwrap();
        assert_eq!(linux.platform, Platform::LinuxX86_64);
        assert_eq!(linux.node, None);
        let linux_arm = parse(Some("linux-aarch64"), None).unwrap();
        assert_eq!(linux_arm.platform, Platform::LinuxAarch64);
        assert_eq!(linux_arm.node, None);
        let darwin = parse(Some("darwin-arm64"), Some("nick")).unwrap();
        assert_eq!(darwin.platform, Platform::DarwinArm64);
        assert_eq!(darwin.node.as_deref(), Some("nick"));
        assert!(parse(Some("windows"), None).is_err());
    }

    #[test]
    fn only_own_https_download_urls_can_be_renewed() {
        let origin = AssetOrigin::parse("https://gateway.orbit:8443").unwrap();
        let commit = commit();
        let url = origin.url(&commit, Platform::LinuxX86_64);
        assert_eq!(
            origin.asset(&url),
            Some((commit.as_str(), Platform::LinuxX86_64))
        );
        let mut foreign = url.clone();
        foreign.set_host(Some("other.orbit")).unwrap();
        assert_eq!(origin.asset(&foreign), None);
        assert!(AssetOrigin::parse("https://user@gateway.orbit").is_err());
    }

    #[test]
    fn linux_pins_keep_their_url_and_darwin_pins_name_the_platform() {
        let origin = AssetOrigin::parse("https://gateway.orbit").unwrap();
        let commit = commit();
        let linux = origin.pin(&commit, Platform::LinuxX86_64, "b".repeat(64));
        assert_eq!(
            linux.url,
            format!("https://gateway.orbit/api/v1/hub/agent-assets/{commit}/download")
        );
        let linux_arm = origin.pin(&commit, Platform::LinuxAarch64, "b".repeat(64));
        assert_eq!(
            linux_arm.url,
            format!("{}?platform=linux-aarch64", linux.url)
        );
        let parsed_arm = Url::parse(&linux_arm.url).unwrap();
        assert_eq!(
            origin.asset(&parsed_arm),
            Some((commit.as_str(), Platform::LinuxAarch64))
        );
        let darwin = origin.pin(&commit, Platform::DarwinArm64, "b".repeat(64));
        assert_eq!(
            darwin.url,
            format!(
                "https://gateway.orbit/api/v1/hub/agent-assets/{commit}/download?platform=darwin-arm64"
            )
        );
        let parsed = Url::parse(&darwin.url).unwrap();
        assert_eq!(
            origin.asset(&parsed),
            Some((commit.as_str(), Platform::DarwinArm64))
        );
        for bad in [
            "platform=windows",
            "platform=darwin-arm64&platform=darwin-arm64",
        ] {
            let url = Url::parse(&format!("{}?{bad}", linux.url)).unwrap();
            assert_eq!(origin.asset(&url), None, "{bad}");
        }
    }

    #[test]
    fn pin_urls_carry_at_most_a_known_platform_and_name_the_origin() {
        let origin = AssetOrigin::parse("https://gateway.orbit").unwrap();
        let base = format!(
            "https://gateway.orbit/api/v1/hub/agent-assets/{}/download",
            commit()
        );
        assert!(origin.owns_pin(&base));
        for good in [
            "?platform=darwin-arm64",
            "?platform=linux-x86_64",
            "?platform=linux-aarch64",
        ] {
            assert!(origin.owns_pin(&format!("{base}{good}")), "{good}");
        }
        for bad in [
            "?",
            "?foo=bar",
            "?platform=bogus",
            "?platform=darwin-arm64&extra=1",
            "?platform=darwin-arm64&platform=darwin-arm64",
            "#x",
        ] {
            assert!(!origin.owns_pin(&format!("{base}{bad}")), "{bad}");
        }
        assert!(!origin.owns_pin(&base.replace("https://", "http://")));
        assert!(!origin.owns_pin(&base.replace("https://", "https://u@")));
        assert!(!origin.owns_pin(&base.replace("/download", "/other")));
        assert!(!origin.owns_pin(&base.replace("gateway.orbit", "evil.example")));
        assert!(!origin.owns_pin(&format!(
            "{}?platform=darwin-arm64",
            base.replace("gateway.orbit", "evil.example")
        )));
    }

    #[test]
    fn only_the_current_path_names_an_agent_asset() {
        let origin = AssetOrigin::parse("https://hub.orbit").unwrap();
        let current = origin.pin(&commit(), Platform::DarwinArm64, "b".repeat(64));
        assert!(origin.owns_pin(&current.url));
        let mut former = current.clone();
        former.url = current.url.replace("/api/v1/hub/", "/api/v1/gateway/");
        assert_ne!(former.url, current.url);
        assert_eq!(origin.pin_target(&former.url), None);
        assert_eq!(origin.current_pin(&former), former);
        assert!(origin.sign(&former, "mac").is_err());
    }

    #[test]
    fn pins_stay_owned_when_the_hub_changes_between_its_private_names() {
        let path = format!("/api/v1/hub/agent-assets/{}/download", commit());
        for (origin, other) in [
            ("https://hub.orbit", "https://gateway.orbit"),
            ("https://gateway.orbit", "https://hub.orbit"),
            ("https://hub.orbit:8443", "https://gateway.orbit:8443"),
        ] {
            let origin = AssetOrigin::parse(origin).unwrap();
            assert!(origin.owns_pin(&format!("{other}{path}")), "{other}");
            let stored = AssetOrigin::parse(other).unwrap().pin(
                &commit(),
                Platform::DarwinArm64,
                "b".repeat(64),
            );
            assert!(origin.owns_pin(&stored.url), "{other}");
            assert_eq!(
                origin.current_pin(&stored),
                origin.pin(&commit(), Platform::DarwinArm64, "b".repeat(64))
            );
        }
        let hub = AssetOrigin::parse("https://hub.orbit").unwrap();
        for foreign in [
            "https://gateway.orbit:8443",
            "http://gateway.orbit",
            "https://gateway.example.com",
            "https://evil.gateway.orbit",
        ] {
            assert!(!hub.owns_pin(&format!("{foreign}{path}")), "{foreign}");
        }
        let elsewhere = AssetOrigin::parse("https://releases.example.com").unwrap();
        for name in crate::vpn_zone::HUB_NAMES {
            assert!(
                !elsewhere.owns_pin(&format!("https://{name}{path}")),
                "{name}"
            );
        }
    }

    #[test]
    fn download_grants_bind_the_platform_for_linux_aarch64() {
        let commit = commit();
        let digest = "b".repeat(64);
        let mut arm = Grant::new(KEY, &commit, Platform::LinuxAarch64, None, &digest, 100).unwrap();
        assert!(arm.verify(KEY, &commit, "arm-web", 100));
        // Mutating platform to x86_64 or darwin fails HMAC verification.
        for wrong in [Platform::LinuxX86_64, Platform::DarwinArm64] {
            arm.platform = wrong;
            assert!(!arm.verify(KEY, &commit, "arm-web", 100));
        }
        // An x86_64 grant cannot be replayed as linux-aarch64.
        let mut x86 = Grant::new(KEY, &commit, Platform::LinuxX86_64, None, &digest, 100).unwrap();
        x86.platform = Platform::LinuxAarch64;
        assert!(!x86.verify(KEY, &commit, "arm-web", 100));
    }

    #[test]
    fn nodes_map_to_their_agent_build() {
        use orbit_proto::role_settings::{LinuxArchitecture, RoleSettings};

        let make_node = |platform: &str, arch: Option<LinuxArchitecture>| crate::db::Node {
            id: crate::node_id::NodeId::new(),
            name: "n1".into(),
            host: "10.0.0.2".into(),
            version: None,
            created_at: chrono::Utc::now(),
            roles: Vec::new(),
            nats_key: None,
            seal_key: None,
            platform: platform.into(),
            login_user: None,
            wireguard_public_key: None,
            wireguard_ip: None,
            lan_ip: None,
            dns_server_override: None,
            agent: true,
            settings: RoleSettings {
                linux_architecture: arch,
                ..RoleSettings::default()
            },
            offline_since: None,
            tags: Vec::new(),
            firewall: Default::default(),
        };

        assert_eq!(
            Platform::for_node(&make_node("linux", None)),
            Some(Platform::LinuxX86_64)
        );
        assert_eq!(
            Platform::for_node(&make_node("linux", Some(LinuxArchitecture::X86_64))),
            Some(Platform::LinuxX86_64)
        );
        assert_eq!(
            Platform::for_node(&make_node("linux", Some(LinuxArchitecture::Aarch64))),
            Some(Platform::LinuxAarch64)
        );
        assert_eq!(
            Platform::for_node(&make_node("macos", None)),
            Some(Platform::DarwinArm64)
        );
        assert_eq!(Platform::for_node(&make_node("windows", None)), None);
        assert!(Platform::LinuxX86_64.is_linux());
        assert!(Platform::LinuxAarch64.is_linux());
        assert!(!Platform::DarwinArm64.is_linux());
    }
}
