//! Orbit's published main builds: the commit-keyed `orbit-hub`, `orbit-agent` and `orbit-bus` assets and their `.sha256` checksums
//! on the repository's `builds-main` release, as CI's `tools/ci-plan/github.py publish` uploads them. Main's CI
//! publishes a binary only for a push that changed its release inputs, so a commit holds any of them, or none.
//!
//! The Hub and the agent are each published as an archive of one regular file, `<stem>-<commit>-linux-x86_64.tar.gz`, and
//! the message bus as its bare executable, `<stem>-<commit>-linux-x86_64`. A commit that holds only the Hub's bare
//! executable is read as well
//! ([`BinaryNames::published_names`]).
//!
//! The agent reads the release and downloads an asset itself, with the Project's read token when the order carries one
//! and through the node's egress proxy, so the token never enters the Instance container. A download is kept only when
//! its bytes match both the checksum asset and the digest GitHub recorded for the upload.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use reqwest::{Client, Method, Response, StatusCode, Url, header};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

/// The rolling release CI publishes main's builds to.
pub const TAG: &str = "builds-main";
/// The branch whose builds it holds.
pub const BRANCH: &str = "main";
/// The platform every published asset is built for.
pub const ARCH: &str = "x86_64";

/// What an asset that is an archive of the one executable ends in.
pub const ARCHIVE: &str = ".tar.gz";

const MAX_ASSET: u64 = 256 * 1024 * 1024;
const MAX_CHECKSUM: u64 = 512;
const MAX_LISTING: usize = 4 * 1024 * 1024;
const PAGE: usize = 100;

/// One of the runtime's binaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Binary {
    Hub,
    Agent,
    /// The message bus that runs beside the Hub, in a runtime whose Hub has `bus-config`.
    Bus,
}

/// Cargo, the release planner, the installed runtime and CI publication can rename independently.
#[derive(Debug, Clone, Copy)]
pub(super) struct BinaryNames {
    pub role: Binary,
    pub cargo_package: &'static str,
    pub release_token: &'static str,
    pub executable: &'static str,
    pub asset_stem: &'static str,
    /// The one name an older planner or checkout uses for the same binary, in place of `release_token` and `executable`.
    /// No published asset is looked up under it.
    pub former: Option<&'static str>,
}

impl Binary {
    pub const ALL: [Self; 3] = [Self::Hub, Self::Agent, Self::Bus];

    pub(super) const fn names(self) -> BinaryNames {
        match self {
            Self::Hub => BinaryNames {
                role: self,
                cargo_package: "orbit-hub",
                release_token: "orbit-hub",
                executable: "orbit-hub",
                asset_stem: "orbit-hub",
                former: Some("orbit-gateway"),
            },
            Self::Agent => BinaryNames {
                role: self,
                cargo_package: "orbit-agent",
                release_token: "orbit-agent",
                executable: "orbit-agent",
                asset_stem: "orbit-agent",
                former: None,
            },
            Self::Bus => BinaryNames {
                role: self,
                cargo_package: "orbit-bus",
                release_token: "orbit-bus",
                executable: "orbit-bus",
                asset_stem: "orbit-bus",
                former: None,
            },
        }
    }

    /// Its asset on [`TAG`] for `commit`.
    #[cfg(test)]
    #[must_use]
    pub fn asset(self, commit: &str) -> String {
        self.names().asset(commit)
    }
}

impl BinaryNames {
    pub(super) fn changed_in(self, releases: &[String]) -> bool {
        releases.iter().any(|token| self.released_as(token))
    }

    /// Whether the release planner's `token` names this binary.
    pub(super) fn released_as(self, token: &str) -> bool {
        token == self.release_token || Some(token) == self.former
    }

    /// The name CI publishes it under for `commit`: an archive, but for the message bus.
    pub(super) fn asset(self, commit: &str) -> String {
        match self.role {
            Binary::Hub | Binary::Agent => format!("{}{ARCHIVE}", self.bare(commit)),
            Binary::Bus => self.bare(commit),
        }
    }

    /// Every name its asset for `commit` may have on [`TAG`], preferred first: the archive, then for the Hub the bare
    /// executable.
    pub(super) fn published_names(self, commit: &str) -> impl Iterator<Item = String> {
        let bare = match self.role {
            Binary::Hub => Some(self.bare(commit)),
            Binary::Agent | Binary::Bus => None,
        };
        std::iter::once(self.asset(commit)).chain(bare)
    }

    fn bare(self, commit: &str) -> String {
        format!("{}-{commit}-linux-{ARCH}", self.asset_stem)
    }
}

/// A verified download in the agent's private temporary folder.
#[derive(Debug)]
pub struct Fetched {
    /// The asset's name on [`TAG`]: an archive when it ends in [`ARCHIVE`].
    pub name: String,
    pub path: PathBuf,
    pub sha256: String,
}

/// The published builds, as the fleet phase reads them.
pub trait Releases {
    /// Whether a complete pair (asset and checksum, both uploaded) of `binary` exists for `commit`.
    ///
    /// # Errors
    ///
    /// Why the release could not be read.
    fn has(&mut self, binary: Binary, commit: &str) -> Result<bool, String>;

    /// Downloads `binary` of `commit` and verifies it ([`Releases`] keeps it only when it matches its checksum).
    ///
    /// # Errors
    ///
    /// Why the asset is missing, unreadable or does not verify.
    fn fetch(&mut self, binary: Binary, commit: &str) -> Result<Fetched, String>;

    /// One independent result per request, in request order.
    fn fetch_many(&mut self, requests: &[(Binary, &str)]) -> Vec<Result<Fetched, String>> {
        requests
            .iter()
            .map(|&(binary, commit)| self.fetch(binary, commit))
            .collect()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Asset {
    id: u64,
    name: String,
    state: String,
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    id: u64,
}

/// The `builds-main` release of a github.com repository.
pub struct GitHub {
    /// `https://api.github.com/repos/<owner>/<name>`.
    repository: String,
    token: Option<Zeroizing<String>>,
    client: Client,
    /// Uploaded assets by name; read once, on first use. `None` until then.
    assets: Option<HashMap<String, Asset>>,
    folder: tempfile::TempDir,
}

/// `owner/name` of an `https://github.com/<owner>/<name>[.git]` URL; none for any other repository.
#[must_use]
pub fn github_repository(url: &str) -> Option<String> {
    let path = url.strip_prefix("https://github.com/")?;
    let path = path.strip_suffix('/').unwrap_or(path);
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    let token = |s: &str| {
        !s.is_empty()
            && s.len() <= 100
            && !s.starts_with('.')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (token(owner) && token(name)).then(|| format!("{owner}/{name}"))
}

impl GitHub {
    /// The release of `repository` (`owner/name`), read with `token` when one is given (a public repository needs
    /// none).
    ///
    /// # Errors
    ///
    /// When no HTTP client or temporary folder can be made.
    pub fn new(repository: &str, token: Option<&str>) -> Result<Self, String> {
        let mut builder =
            orbit_http::hardened_client(Duration::from_secs(10), Duration::from_secs(60))
                .timeout(Duration::from_secs(300));
        // The node's egress proxy, as Node HTTPS fetches use it; the token travels inside the TLS tunnel.
        if let Some(proxy) = orbit_host::egress_proxy() {
            builder = builder
                .proxy(reqwest::Proxy::https(&proxy).map_err(|_| "the egress proxy is not a URL")?);
        }
        Ok(Self {
            repository: format!("https://api.github.com/repos/{repository}"),
            token: token.map(|t| Zeroizing::new(t.to_owned())),
            client: builder
                .build()
                .map_err(|_| "no HTTP client for the published builds")?,
            assets: None,
            folder: tempfile::Builder::new()
                .prefix("orbit-published-")
                .tempdir()
                .map_err(|e| format!("a folder for the published builds: {e}"))?,
        })
    }

    async fn get(&self, path: &str, accept: &'static str) -> Result<Response, String> {
        let mut request = self
            .client
            .request(Method::GET, format!("{}{path}", self.repository))
            .header(header::ACCEPT, accept)
            .header(header::USER_AGENT, "orbit-agent")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(token) = &self.token {
            request = request.bearer_auth(token.as_str());
        }
        // The error never carries the request, so no URL or header reaches a message.
        request
            .send()
            .await
            .map_err(|e| format!("GitHub did not answer ({})", kind(&e)))
    }

    async fn listing(&self) -> Result<HashMap<String, Asset>, String> {
        let response = self
            .get(
                &format!("/releases/tags/{TAG}"),
                "application/vnd.github+json",
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(HashMap::new());
        }
        let release: Release = json(response).await?;
        let mut assets = HashMap::new();
        for page in 1.. {
            let path = format!(
                "/releases/{}/assets?per_page={PAGE}&page={page}",
                release.id
            );
            let rows: Vec<Asset> =
                json(self.get(&path, "application/vnd.github+json").await?).await?;
            let more = rows.len() == PAGE;
            assets.extend(
                rows.into_iter()
                    .filter(|a| a.state == "uploaded")
                    .map(|a| (a.name.clone(), a)),
            );
            if !more || page >= 20 {
                break;
            }
        }
        Ok(assets)
    }

    fn assets(&mut self) -> Result<&HashMap<String, Asset>, String> {
        if self.assets.is_none() {
            let read = block_on(self.listing())??;
            self.assets = Some(read);
        }
        Ok(self.assets.as_ref().expect("read above"))
    }

    fn pair(&mut self, binary: Binary, commit: &str) -> Result<Option<(Asset, Asset)>, String> {
        let assets = self.assets()?;
        Ok(published_pair(assets, binary, commit))
    }

    async fn download(
        &self,
        asset: &Asset,
        limit: u64,
        out: &mut impl std::io::Write,
    ) -> Result<String, String> {
        let response = self
            .get(
                &format!("/releases/assets/{}", asset.id),
                "application/octet-stream",
            )
            .await?;
        let mut response = follow(&self.client, response).await?;
        if response.content_length().is_some_and(|n| n > limit) {
            return Err(format!("{} is larger than {limit} bytes", asset.name));
        }
        let mut digest = Sha256::new();
        let mut size = 0u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("{}: the download broke off ({})", asset.name, kind(&e)))?
        {
            size += chunk.len() as u64;
            if size > limit {
                return Err(format!("{} is larger than {limit} bytes", asset.name));
            }
            digest.update(&chunk);
            out.write_all(&chunk)
                .map_err(|e| format!("{}: {e}", asset.name))?;
        }
        if size != asset.size {
            return Err(format!(
                "{}: {size} bytes, not the {} listed",
                asset.name, asset.size
            ));
        }
        Ok(format!("{:x}", digest.finalize()))
    }

    async fn fetch_pair(&self, (asset, checksum): (Asset, Asset)) -> Result<Fetched, String> {
        let mut text = Vec::new();
        self.download(&checksum, MAX_CHECKSUM, &mut text).await?;
        let wanted = parse_checksum(&text, &asset.name)?;
        if let Some(recorded) = asset.digest.as_deref()
            && recorded != format!("sha256:{wanted}")
        {
            return Err(format!(
                "{}: its checksum asset and GitHub's digest disagree",
                asset.name
            ));
        }
        let path = self.folder.path().join(&asset.name);
        let mut file = std::fs::File::create(&path).map_err(|e| format!("{}: {e}", asset.name))?;
        let found = self.download(&asset, MAX_ASSET, &mut file).await?;
        file.flush().map_err(|e| format!("{}: {e}", asset.name))?;
        verified(&asset.name, &found, &wanted)?;
        Ok(Fetched {
            name: asset.name,
            path,
            sha256: found,
        })
    }
}

impl Releases for GitHub {
    fn has(&mut self, binary: Binary, commit: &str) -> Result<bool, String> {
        Ok(self.pair(binary, commit)?.is_some())
    }

    fn fetch(&mut self, binary: Binary, commit: &str) -> Result<Fetched, String> {
        self.fetch_many(&[(binary, commit)])
            .pop()
            .expect("one request")
    }

    fn fetch_many(&mut self, requests: &[(Binary, &str)]) -> Vec<Result<Fetched, String>> {
        let mut names = HashSet::new();
        let pairs: Vec<_> = requests
            .iter()
            .map(|&(binary, commit)| {
                let pair = self.pair(binary, commit)?.ok_or_else(|| {
                    let names: Vec<_> = binary.names().published_names(commit).collect();
                    format!("{TAG} has no {} pair", names.join(" or "))
                })?;
                if !names.insert(pair.0.name.clone()) {
                    return Err(format!("duplicate download of {}", pair.0.name));
                }
                Ok(pair)
            })
            .collect();
        block_on(async {
            futures::future::join_all(
                pairs
                    .into_iter()
                    .map(|pair| async { self.fetch_pair(pair?).await }),
            )
            .await
        })
        .unwrap_or_else(|e| requests.iter().map(|_| Err(e.clone())).collect())
    }
}

/// The first complete pair of `binary` at `commit`. A pair never takes its asset from one name and its checksum from
/// another.
pub(super) fn published_pair(
    assets: &HashMap<String, Asset>,
    binary: Binary,
    commit: &str,
) -> Option<(Asset, Asset)> {
    binary
        .names()
        .published_names(commit)
        .find_map(|name| complete_pair(assets, &name))
}

/// The asset `name` and its checksum when both are uploaded and within their bounds.
fn complete_pair(assets: &HashMap<String, Asset>, name: &str) -> Option<(Asset, Asset)> {
    let asset = assets.get(name)?;
    let checksum = assets.get(&format!("{name}.sha256"))?;
    ((1..=MAX_ASSET).contains(&asset.size) && (1..=MAX_CHECKSUM).contains(&checksum.size))
        .then(|| (asset.clone(), checksum.clone()))
}

/// Fails unless the downloaded bytes' SHA-256 is the published one.
fn verified(name: &str, found: &str, wanted: &str) -> Result<(), String> {
    if found == wanted {
        Ok(())
    } else {
        Err(format!(
            "{name}: the download's SHA-256 is not the published one"
        ))
    }
}

/// The digest a checksum asset names for `name`: `<64 hex>  <name>`, one line.
fn parse_checksum(bytes: &[u8], name: &str) -> Result<String, String> {
    let bad = || format!("{name}.sha256 is not a checksum of {name}");
    let line = std::str::from_utf8(bytes)
        .map_err(|_| bad())?
        .trim_end_matches(['\r', '\n']);
    let (digest, file) = line.split_once("  ").ok_or_else(bad)?;
    if file != name || !is_hex(digest, 64) {
        return Err(bad());
    }
    Ok(digest.to_owned())
}

pub(super) fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// GitHub answers an asset download with a redirect to signed storage; that request carries no token.
async fn follow(client: &Client, response: Response) -> Result<Response, String> {
    let response = if matches!(
        response.status(),
        StatusCode::FOUND | StatusCode::TEMPORARY_REDIRECT | StatusCode::MOVED_PERMANENTLY
    ) {
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .and_then(|l| Url::parse(l).ok())
            .filter(|u| {
                u.scheme() == "https"
                    && u.username().is_empty()
                    && u.password().is_none()
                    && u.host_str().is_some()
            })
            .ok_or("GitHub's download redirect is not an HTTPS URL")?;
        client
            .get(location)
            .header(header::USER_AGENT, "orbit-agent")
            .send()
            .await
            .map_err(|e| format!("the asset storage did not answer ({})", kind(&e)))?
    } else {
        response
    };
    if response.status() == StatusCode::OK {
        Ok(response)
    } else {
        Err(format!("the download answered {}", response.status()))
    }
}

async fn json<T: serde::de::DeserializeOwned>(response: Response) -> Result<T, String> {
    let status = response.status();
    if !status.is_success() {
        return Err(format!("GitHub answered {status}"));
    }
    orbit_http::read_bounded_json(response, MAX_LISTING)
        .await
        .map_err(|_| "GitHub's answer is not a release listing".to_owned())
}

/// What kind of transport failure, without the URL `reqwest` puts in its message.
fn kind(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "no connection"
    } else {
        "transport error"
    }
}

fn block_on<F: std::future::Future>(future: F) -> Result<F::Output, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|rt| rt.block_on(future))
        .map_err(|e| format!("no runtime for the published builds: {e}"))
}

#[cfg(test)]
pub(super) const DIVERGENT: BinaryNames = BinaryNames {
    role: Binary::Hub,
    cargo_package: "build-package",
    release_token: "planner-token",
    executable: "installed-bin",
    asset_stem: "published-file",
    former: Some("former-file"),
};

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str, size: u64) -> (String, Asset) {
        (
            name.to_owned(),
            Asset {
                id: 1,
                name: name.to_owned(),
                state: "uploaded".into(),
                size,
                digest: None,
            },
        )
    }

    #[test]
    fn asset_names_prefer_the_archive_and_keep_the_bare_hub_name() {
        let c = "a".repeat(40);
        let names = |binary: Binary| binary.names().published_names(&c).collect::<Vec<_>>();
        assert_eq!(
            names(Binary::Hub),
            [
                format!("orbit-hub-{c}-linux-x86_64.tar.gz"),
                format!("orbit-hub-{c}-linux-x86_64"),
            ]
        );
        assert_eq!(
            names(Binary::Agent),
            [format!("orbit-agent-{c}-linux-x86_64.tar.gz")]
        );
        for binary in Binary::ALL {
            assert_eq!(binary.asset(&c), names(binary)[0]);
            assert_eq!(
                binary.asset(&c).ends_with(ARCHIVE),
                binary != Binary::Bus,
                "{binary:?}"
            );
        }
    }

    /// CI publishes the message bus as its bare executable, and nothing is looked up as its archive.
    #[test]
    fn the_message_bus_is_published_bare() {
        let commit = "a".repeat(40);
        let bus = Binary::Bus.names();
        let bare = format!("orbit-bus-{commit}-linux-x86_64");
        assert_eq!(bus.asset(&commit), bare);
        assert_eq!(bus.published_names(&commit).collect::<Vec<_>>(), [bare]);
        assert!(bus.released_as("orbit-bus") && !bus.released_as("orbit-hub"));
    }

    #[test]
    fn only_the_published_name_identifies_the_checksum() {
        let name = DIVERGENT.asset("main");
        let mut assets = HashMap::from([
            asset(&name, 10),
            asset("installed-bin-main-linux-x86_64.tar.gz.sha256", 100),
        ]);
        assert!(complete_pair(&assets, &name).is_none());
        assets.extend([asset("published-file-main-linux-x86_64.tar.gz.sha256", 100)]);
        let (file, _) = complete_pair(&assets, &name).unwrap();
        let digest = "b".repeat(64);
        let wrong = format!("{digest}  installed-bin-main-linux-x86_64.tar.gz");
        assert!(parse_checksum(wrong.as_bytes(), &file.name).is_err());
        let checksum = format!("{digest}  published-file-main-linux-x86_64.tar.gz");
        let wanted = parse_checksum(checksum.as_bytes(), &file.name).unwrap();
        assert!(verified(&file.name, &"c".repeat(64), &wanted).is_err());
    }

    /// A binary counts only with its checksum, each within its bound; CI publishes each binary on its own.
    #[test]
    fn only_a_complete_pair_counts() {
        let c = "a".repeat(40);
        let former = Binary::Hub.asset(&c);
        let agent = Binary::Agent.asset(&c);
        let assets: HashMap<_, _> = [
            asset(&former, 10),
            asset(&format!("{former}.sha256"), 100),
            asset(&agent, 10),
        ]
        .into();
        assert!(complete_pair(&assets, &former).is_some());
        assert!(complete_pair(&assets, &agent).is_none(), "no checksum");
        let oversized: HashMap<_, _> = [
            asset(&former, MAX_ASSET + 1),
            asset(&format!("{former}.sha256"), 100),
        ]
        .into();
        assert!(complete_pair(&oversized, &former).is_none());
    }

    /// The Hub's archive, then its bare executable: the first complete pair in that order, never an asset of one with the
    /// checksum of another, and never a pair under the Hub's former name.
    #[test]
    fn a_hub_pair_is_the_archive_first_then_bare_and_only_under_its_own_name() {
        let c = "a".repeat(40);
        let [hub, former] = ["orbit-hub", "orbit-gateway"].map(|n| format!("{n}-{c}-linux-x86_64"));
        let archive = format!("{hub}{ARCHIVE}");
        let [archive_sum, hub_sum, former_sum] =
            [&archive, &hub, &former].map(|n| format!("{n}.sha256"));
        let found = |names: &[&String]| {
            let assets = names.iter().map(|name| asset(name, 10)).collect();
            published_pair(&assets, Binary::Hub, &c).map(|(file, sum)| (file.name, sum.name))
        };
        let archive_pair = Some((archive.clone(), archive_sum.clone()));
        let hub_pair = Some((hub.clone(), hub_sum.clone()));
        // Each form alone: a commit from before the archive still has its bare pair.
        assert_eq!(found(&[&archive, &archive_sum]), archive_pair);
        assert_eq!(found(&[&hub, &hub_sum]), hub_pair);
        // The archive is preferred.
        let all = [&former, &former_sum, &hub, &hub_sum, &archive, &archive_sum];
        assert_eq!(found(&all), archive_pair);
        assert_eq!(found(&all[..4]), hub_pair);
        // An incomplete archive pair does not count; the complete bare pair beside it does.
        assert_eq!(found(&[&archive, &hub, &hub_sum]), hub_pair);
        // A complete former pair stands in for no missing part of the Hub's own.
        assert_eq!(found(&[&former, &former_sum]), None);
        assert_eq!(found(&[&former, &former_sum, &hub]), None);
        assert_eq!(found(&[&former, &former_sum, &hub_sum]), None);
        assert_eq!(found(&[&former, &former_sum, &archive]), None);
        for mixed in [
            [&archive, &hub_sum],
            [&hub, &archive_sum],
            [&hub, &former_sum],
        ] {
            assert_eq!(found(&mixed), None);
        }
        // The agent has no bare form.
        let agent = format!("orbit-agent-{c}-linux-x86_64");
        let assets = [asset(&agent, 10), asset(&format!("{agent}.sha256"), 10)].into();
        assert!(published_pair(&assets, Binary::Agent, &c).is_none());
    }

    #[test]
    fn a_checksum_names_its_asset_and_a_mismatch_is_refused() {
        let d = "b".repeat(64);
        assert_eq!(
            parse_checksum(
                format!("{d}  orbit-gateway-x\n").as_bytes(),
                "orbit-gateway-x"
            )
            .unwrap(),
            d
        );
        for bad in [
            format!("{d}  other\n"),
            format!("{d} orbit-gateway-x\n"),
            format!("{}  orbit-gateway-x\n", "B".repeat(64)),
            "x  orbit-gateway-x".into(),
        ] {
            assert!(
                parse_checksum(bad.as_bytes(), "orbit-gateway-x").is_err(),
                "{bad}"
            );
        }
        assert!(verified("a", &d, &d).is_ok());
        assert!(verified("a", &"c".repeat(64), &d).is_err());
    }

    #[tokio::test]
    async fn concurrent_downloads_verify_independently() {
        use axum::{Router, extract::Path, routing::get};
        use std::sync::Arc;
        use tokio::sync::Barrier;

        for corrupt in [false, true] {
            let mut github = GitHub::new("owner/repo", None).unwrap();
            let mut assets = HashMap::new();
            let mut bodies = Vec::new();
            for binary in Binary::ALL {
                let name = binary.asset("main");
                let bytes = binary.names().executable;
                let digest = format!("{:x}", Sha256::digest(bytes));
                let checksum = format!("{digest}  {name}");
                for (key, body) in [
                    (name.clone(), bytes.to_owned()),
                    (format!("{name}.sha256"), checksum),
                ] {
                    let (_, mut row) = asset(&key, body.len() as u64);
                    row.id = bodies.len() as u64;
                    if key == name {
                        row.digest = Some(format!("sha256:{digest}"));
                    }
                    assets.insert(key, row);
                    bodies.push(body);
                }
            }
            if corrupt {
                bodies[0].replace_range(..1, "X");
            }
            github.assets = Some(assets);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            github.repository = format!("http://{}", listener.local_addr().unwrap());
            let timeout = Duration::from_secs(10);
            github.client = orbit_http::hardened_client(timeout, timeout)
                .no_proxy()
                .timeout(timeout)
                .build()
                .unwrap();
            // Only binary requests rendezvous. A sequential client cannot get its first binary.
            let barrier = Arc::new(Barrier::new(2));
            let app = Router::new().route(
                "/releases/assets/{id}",
                get(move |Path(id): Path<usize>| {
                    let body = bodies[id].clone();
                    let barrier = barrier.clone();
                    async move {
                        if id == 0 || id == 2 {
                            barrier.wait().await;
                        }
                        body
                    }
                }),
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            tokio::task::spawn_blocking(move || {
                let mut results = github.fetch_many(&[
                    (Binary::Hub, "main"),
                    (Binary::Agent, "main"),
                    (Binary::Hub, "main"),
                ]);
                assert!(results.pop().unwrap().unwrap_err().contains("duplicate"));
                for (binary, result) in Binary::ALL.into_iter().zip(results) {
                    if corrupt && binary == Binary::Hub {
                        assert!(result.unwrap_err().contains("SHA-256"));
                    } else {
                        let fetched = result.unwrap();
                        assert_eq!(fetched.name, binary.asset("main"));
                        assert_eq!(
                            std::fs::read_to_string(fetched.path).unwrap(),
                            binary.names().executable
                        );
                        assert_eq!(
                            fetched.sha256,
                            format!("{:x}", Sha256::digest(binary.names().executable))
                        );
                    }
                }
            })
            .await
            .unwrap();
            server.abort();
        }
    }

    /// Opt-in, against GitHub: `ORBIT_TEST_BUILDS_MAIN=<owner/name>@<commit>` reads that commit's pairs from the
    /// repository's `builds-main` and verifies both downloads.
    #[test]
    fn fetches_and_verifies_a_published_pair_from_github() {
        let Ok(target) = std::env::var("ORBIT_TEST_BUILDS_MAIN") else {
            return;
        };
        let (repository, commit) = target.split_once('@').expect("<owner/name>@<commit>");
        let mut github = GitHub::new(repository, None).unwrap();
        for binary in Binary::ALL {
            let started = std::time::Instant::now();
            assert!(github.has(binary, commit).unwrap(), "{binary:?}");
            let fetched = github.fetch(binary, commit).unwrap();
            let bytes = std::fs::read(&fetched.path).unwrap();
            assert_eq!(format!("{:x}", Sha256::digest(&bytes)), fetched.sha256);
            eprintln!(
                "{}: {} bytes in {:.1}s",
                binary.asset(commit),
                bytes.len(),
                started.elapsed().as_secs_f64()
            );
        }
        assert!(!github.has(Binary::Hub, &"0".repeat(40)).unwrap());
    }

    #[test]
    fn only_github_com_repositories_have_published_builds() {
        assert_eq!(
            github_repository("https://github.com/hardimpactdev/orbit.git").as_deref(),
            Some("hardimpactdev/orbit")
        );
        assert_eq!(
            github_repository("https://github.com/hardimpactdev/orbit").as_deref(),
            Some("hardimpactdev/orbit")
        );
        for other in [
            "https://gitlab.com/a/b",
            "https://github.com/a",
            "https://github.com/a/b/c",
            "https://user@github.com/a/b",
            "http://github.com/a/b",
            "https://github.com/../b",
        ] {
            assert_eq!(github_repository(other), None, "{other}");
        }
    }
}
