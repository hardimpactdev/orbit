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

    fn url(&self, commit: &str) -> Url {
        let mut url = self.0.clone();
        url.set_path(&format!("{PATH}{commit}/download"));
        url
    }

    pub fn pin(&self, commit: &str, digest: String) -> Release {
        Release {
            url: self.url(commit).into(),
            sha256: digest,
            source: "orbit-agent".into(),
            unit: None,
        }
    }

    fn commit<'a>(&self, url: &'a Url) -> Option<&'a str> {
        if url.origin() != self.0.origin() || !url.username().is_empty() || url.password().is_some()
        {
            return None;
        }
        let sha = url.path().strip_prefix(PATH)?.strip_suffix("/download")?;
        hex(sha, 40).then_some(sha)
    }

    pub fn sign(&self, pin: &Release) -> anyhow::Result<Release> {
        let mut release = pin.clone();
        let url = Url::parse(&pin.url)?;
        let commit = self
            .commit(&url)
            .ok_or_else(|| anyhow::anyhow!("invalid agent asset URL"))?;
        let config = laravel::config();
        let key = config
            .app
            .key
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("missing APP_KEY"))?;
        let grant = Grant::new(key, commit, &pin.sha256, chrono::Utc::now().timestamp())?;
        let mut url = self.url(commit);
        url.query_pairs_mut()
            .append_pair("expires", &grant.expires.to_string())
            .append_pair("sha256", &grant.sha256)
            .append_pair("signature", &grant.signature);
        release.url = url.into();
        Ok(release)
    }
}

/// Keep signed URLs out of durable Tool state and mint a fresh grant at dispatch.
/// URLs for external release providers continue through the existing Tool contract.
pub fn for_order(release: &Release) -> anyhow::Result<Release> {
    if let Some(origin) = AssetOrigin::configured()
        && let Ok(url) = Url::parse(&release.url)
        && origin.commit(&url).is_some()
    {
        return origin.sign(release);
    }
    Ok(release.clone())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    expires: i64,
    pub sha256: String,
    signature: String,
}

impl Grant {
    fn new(key: &str, commit: &str, sha256: &str, now: i64) -> anyhow::Result<Self> {
        anyhow::ensure!(hex(sha256, 64), "invalid agent asset checksum");
        let expires = now + TTL_SECS;
        let signature =
            URL_SAFE_NO_PAD.encode(mac(key, commit, sha256, expires).finalize().into_bytes());
        Ok(Self {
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
                mac(key, commit, &self.sha256, self.expires)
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

fn mac(key: &str, commit: &str, digest: &str, expires: i64) -> Hmac<Sha256> {
    let mut mac = Hmac::new_from_slice(key.as_bytes()).expect("HMAC permits keys of any length");
    mac.update(format!("orbit-agent-download\n{commit}\n{digest}\n{expires}").as_bytes());
    mac
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_grants_bind_commit_digest_and_expiration() {
        let key = "test signing key";
        let commit = "a".repeat(40);
        let mut grant = Grant::new(key, &commit, &"b".repeat(64), 100).unwrap();
        assert!(grant.verify(key, &commit, 100 + TTL_SECS));
        assert!(!grant.verify(key, &commit, 101 + TTL_SECS));
        assert!(!grant.verify("wrong key", &commit, 100));
        assert!(!grant.verify(key, &"c".repeat(40), 100));
        grant.sha256 = "d".repeat(64);
        assert!(!grant.verify(key, &commit, 100));
    }

    #[test]
    fn only_own_https_download_urls_can_be_renewed() {
        let origin = AssetOrigin::parse("https://gateway.orbit:8443").unwrap();
        let commit = "a".repeat(40);
        let url = origin.url(&commit);
        assert_eq!(origin.commit(&url), Some(commit.as_str()));
        let mut foreign = url.clone();
        foreign.set_host(Some("other.orbit")).unwrap();
        assert_eq!(origin.commit(&foreign), None);
        assert!(AssetOrigin::parse("https://user@gateway.orbit").is_err());
    }
}
