//! Private agent assets use a stable Tool pin, with a short-lived URL minted for each order.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac as _};
use reqwest::Url;
use serde::Deserialize;
use sha2::Sha256;

use crate::db::tools::Release;

pub const DOWNLOAD_ROUTE: &str = "/gateway/agent-assets/{commit}/download";
const PATH: &str = "/api/v1/gateway/agent-assets/";
// Agent installations run last in tool.converge, which allows up to 30 minutes.
const TTL_SECS: i64 = 35 * 60;

/// A build target for a published Orbit binary.
///
/// Linux is the default: its URLs, grants and stored pins carry no platform.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize)]
pub enum Platform {
    #[default]
    #[serde(rename = "linux-x86_64")]
    LinuxX86_64,
    #[serde(rename = "darwin-arm64")]
    DarwinArm64,
}

impl Platform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "linux-x86_64",
            Self::DarwinArm64 => "darwin-arm64",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "linux-x86_64" => Some(Self::LinuxX86_64),
            "darwin-arm64" => Some(Self::DarwinArm64),
            _ => None,
        }
    }

    /// The agent build a Node runs, by its recorded `platform`.
    pub fn for_node(platform: &str) -> Option<Self> {
        match platform {
            "linux" => Some(Self::LinuxX86_64),
            "macos" => Some(Self::DarwinArm64),
            _ => None,
        }
    }

    fn query(self) -> Option<&'static str> {
        (self != Self::default()).then(|| self.as_str())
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
            "ORBIT_GATEWAY_RELEASE_URL must be an HTTPS origin"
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
        Release {
            url: self.url(commit, platform).into(),
            sha256: digest,
            source: "orbit-agent".into(),
            unit: None,
        }
    }

    /// The commit and platform of one of this origin's download URLs.
    fn asset<'a>(&self, url: &'a Url) -> Option<(&'a str, Platform)> {
        if url.origin() != self.0.origin() || !url.username().is_empty() || url.password().is_some()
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
        let Ok(url) = Url::parse(url) else {
            return false;
        };
        url.fragment().is_none()
            && url.query().is_none_or(|query| {
                query
                    .strip_prefix("platform=")
                    .and_then(Platform::parse)
                    .is_some()
            })
            && self.asset(&url).is_some()
    }

    pub fn sign(&self, pin: &Release) -> anyhow::Result<Release> {
        let mut release = pin.clone();
        let url = Url::parse(&pin.url)?;
        let (commit, platform) = self
            .asset(&url)
            .ok_or_else(|| anyhow::anyhow!("invalid agent asset URL"))?;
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
            &pin.sha256,
            chrono::Utc::now().timestamp(),
        )?;
        let mut url = self.url(commit, platform);
        url.query_pairs_mut()
            .append_pair("expires", &grant.expires.to_string())
            .append_pair("sha256", &grant.sha256)
            .append_pair("signature", &grant.signature);
        release.url = url.into();
        Ok(release)
    }
}

/// The commit a Gateway agent-asset download URL names.
fn download_commit(url: &Url) -> Option<&str> {
    let sha = url.path().strip_prefix(PATH)?.strip_suffix("/download")?;
    hex(sha, 40).then_some(sha)
}

/// Whether `url` is an agent-asset download pin of the Gateway's own configured origin.
pub fn is_own_pin_url(url: &str) -> bool {
    AssetOrigin::configured().is_some_and(|origin| origin.owns_pin(url))
}

/// Keep signed URLs out of durable Tool state and mint a fresh grant at dispatch.
/// A stored pin keeps its platform, so a renewal signs for the same build.
/// URLs for external release providers continue through the existing Tool contract.
pub fn for_order(release: &Release) -> anyhow::Result<Release> {
    if let Some(origin) = AssetOrigin::configured()
        && let Ok(url) = Url::parse(&release.url)
        && origin.asset(&url).is_some()
    {
        return origin.sign(release);
    }
    Ok(release.clone())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    #[serde(default)]
    pub platform: Platform,
    expires: i64,
    pub sha256: String,
    signature: String,
}

impl Grant {
    fn new(
        key: &str,
        commit: &str,
        platform: Platform,
        sha256: &str,
        now: i64,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(hex(sha256, 64), "invalid agent asset checksum");
        let expires = now + TTL_SECS;
        let signature = URL_SAFE_NO_PAD.encode(
            mac(key, commit, platform, sha256, expires)
                .finalize()
                .into_bytes(),
        );
        Ok(Self {
            platform,
            expires,
            sha256: sha256.into(),
            signature,
        })
    }

    pub fn valid(&self, commit: &str) -> bool {
        let config = laravel::config();
        config
            .app
            .key
            .iter()
            .chain(&config.app.previous_keys)
            .any(|key| self.verify(key, commit, chrono::Utc::now().timestamp()))
    }

    fn verify(&self, key: &str, commit: &str, now: i64) -> bool {
        hex(commit, 40)
            && hex(&self.sha256, 64)
            && (now..=now + TTL_SECS).contains(&self.expires)
            && self.signature.len() == 43
            && URL_SAFE_NO_PAD.decode(&self.signature).is_ok_and(|tag| {
                mac(key, commit, self.platform, &self.sha256, self.expires)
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

/// Linux grants keep their original message; other platforms bind the platform too.
fn mac(key: &str, commit: &str, platform: Platform, digest: &str, expires: i64) -> Hmac<Sha256> {
    let mut mac = Hmac::new_from_slice(key.as_bytes()).expect("HMAC permits keys of any length");
    mac.update(format!("orbit-agent-download\n{commit}\n{digest}\n{expires}").as_bytes());
    if let Some(platform) = platform.query() {
        mac.update(format!("\n{platform}").as_bytes());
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
        let mut grant =
            Grant::new(KEY, &commit, Platform::LinuxX86_64, &"b".repeat(64), 100).unwrap();
        assert!(grant.verify(KEY, &commit, 100 + TTL_SECS));
        assert!(!grant.verify(KEY, &commit, 101 + TTL_SECS));
        assert!(!grant.verify("wrong key", &commit, 100));
        assert!(!grant.verify(KEY, &"c".repeat(40), 100));
        grant.sha256 = "d".repeat(64);
        assert!(!grant.verify(KEY, &commit, 100));
    }

    #[test]
    fn linux_grants_keep_their_original_signature() {
        let (commit, digest) = (commit(), "b".repeat(64));
        let grant = Grant::new(KEY, &commit, Platform::LinuxX86_64, &digest, 100).unwrap();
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
    fn download_grants_bind_the_platform() {
        let commit = commit();
        let mut grant =
            Grant::new(KEY, &commit, Platform::DarwinArm64, &"b".repeat(64), 100).unwrap();
        assert!(grant.verify(KEY, &commit, 100));
        grant.platform = Platform::LinuxX86_64;
        assert!(!grant.verify(KEY, &commit, 100));
        let mut grant =
            Grant::new(KEY, &commit, Platform::LinuxX86_64, &"b".repeat(64), 100).unwrap();
        grant.platform = Platform::DarwinArm64;
        assert!(!grant.verify(KEY, &commit, 100));
    }

    #[test]
    fn grants_parse_an_optional_platform() {
        let parse = |platform: Option<&str>| {
            let mut query =
                serde_json::json!({"expires": 1, "sha256": "b".repeat(64), "signature": "x"});
            if let Some(platform) = platform {
                query["platform"] = platform.into();
            }
            serde_json::from_value::<Grant>(query)
        };
        assert_eq!(parse(None).unwrap().platform, Platform::LinuxX86_64);
        let darwin = parse(Some("darwin-arm64")).unwrap();
        assert_eq!(darwin.platform, Platform::DarwinArm64);
        assert!(parse(Some("windows")).is_err());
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
            format!("https://gateway.orbit/api/v1/gateway/agent-assets/{commit}/download")
        );
        let darwin = origin.pin(&commit, Platform::DarwinArm64, "b".repeat(64));
        assert_eq!(
            darwin.url,
            format!(
                "https://gateway.orbit/api/v1/gateway/agent-assets/{commit}/download?platform=darwin-arm64"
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
            "https://gateway.orbit/api/v1/gateway/agent-assets/{}/download",
            commit()
        );
        assert!(origin.owns_pin(&base));
        for good in ["?platform=darwin-arm64", "?platform=linux-x86_64"] {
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
    fn nodes_map_to_their_agent_build() {
        assert_eq!(Platform::for_node("linux"), Some(Platform::LinuxX86_64));
        assert_eq!(Platform::for_node("macos"), Some(Platform::DarwinArm64));
        assert_eq!(Platform::for_node("windows"), None);
    }
}
