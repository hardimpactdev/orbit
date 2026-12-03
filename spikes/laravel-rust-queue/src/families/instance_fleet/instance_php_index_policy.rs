//! PHP Index input observations. The Gateway owns traversal and fingerprint policy.
use std::collections::VecDeque;
use std::fmt::Write as _;

use laravel::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::engine::{self, fail};

const PAGE_LIMIT: u32 = 64;
const LINK_LIMIT: u32 = 40;

pub(super) struct Observer<'a> {
    pub id: i64,
    pub node: i64,
    pub guest: &'a Value,
}

#[derive(Deserialize)]
struct Revision {
    kind: String,
    ctime_unix_seconds: i64,
    ctime_nanoseconds: u32,
    size: u64,
}

impl Revision {
    fn change_time(&self) -> i128 {
        i128::from(self.ctime_unix_seconds) * 1_000_000_000 + i128::from(self.ctime_nanoseconds)
    }
}

impl Observer<'_> {
    pub(super) async fn read(&self, action: &str, path: &str, mut input: Value) -> Result<Value> {
        input["at"] = self.guest.clone();
        input["path"] = json!(path);
        let receipt = engine::request_read(self.id, self.node, "index-observe", action, input)
            .await?
            .filter(|reply| reply["status"] == "output")
            .ok_or_else(observation_failed)?;
        serde_json::from_str(receipt["stdout"].as_str().ok_or_else(observation_failed)?)
            .map_err(|_| observation_failed())
    }

    async fn revision(&self, path: &str) -> Result<Revision> {
        let reply = self
            .read("file.stat", path, json!({"revision": true}))
            .await?;
        if reply["status"] != "revision" {
            return Err(observation_failed());
        }
        serde_json::from_value(reply).map_err(|_| observation_failed())
    }

    pub(super) async fn entries(&self, path: &str) -> Result<Option<Vec<String>>> {
        let mut names = Vec::new();
        loop {
            let Some((page, more)) = self
                .page(path, names.last().map(String::as_str), PAGE_LIMIT)
                .await?
            else {
                return if names.is_empty() {
                    Ok(None)
                } else {
                    Err(observation_failed())
                };
            };
            names.extend(page);
            if !more {
                return Ok(Some(names));
            }
        }
    }

    async fn page(
        &self,
        path: &str,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Option<(Vec<String>, bool)>> {
        let mut query = json!({"entries": {"limit": limit}});
        if let Some(after) = after {
            query["entries"]["after"] = json!(after);
        }
        let reply = self.read("file.read", path, query).await?;
        if reply["state"] == "absent" && after.is_none() {
            return Ok(None);
        }
        let listing = &reply["listing"];
        let page: Vec<String> =
            serde_json::from_value(listing["names"].clone()).map_err(|_| observation_failed())?;
        let more = listing["truncated"]
            .as_bool()
            .ok_or_else(observation_failed)?;
        if reply["state"] != "present"
            || reply["type"] != "directory"
            || listing["state"] != "names"
            || page.len() > limit as usize
            || (more && page.is_empty())
            || !page.windows(2).all(|pair| pair[0] < pair[1])
            || after
                .zip(page.first())
                .is_some_and(|(last, first)| last >= first.as_str())
            || page.iter().any(|name| !one_component(name))
        {
            return Err(observation_failed());
        }
        Ok(Some((page, more)))
    }

    /// One guest file, read in bounded ranges with the same digest and identity throughout.
    pub(super) async fn bounded_bytes(&self, path: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        let mut bytes = Vec::new();
        let mut observed = None::<(String, u64)>;
        loop {
            let at = u64::try_from(bytes.len()).map_err(|_| observation_failed())?;
            let reply = self
                .read(
                    "file.read",
                    path,
                    json!({"content":{"offset":at,"length":32768}}),
                )
                .await?;
            if reply["state"] == "absent" && observed.is_none() {
                return Ok(None);
            }
            if reply["state"] != "present" || reply["type"] != "file" {
                return Err(observation_failed());
            }
            let sha = reply["sha256"].as_str().ok_or_else(observation_failed)?;
            let size = reply["size"].as_u64().ok_or_else(observation_failed)?;
            if size > limit || reply["content"]["offset"] != at {
                return Err(observation_failed());
            }
            let identity = (sha.to_owned(), size);
            if observed
                .as_ref()
                .is_some_and(|previous| previous != &identity)
            {
                return Err(observation_failed());
            }
            observed = Some(identity);
            let block = STANDARD
                .decode(
                    reply["content"]["base64"]
                        .as_str()
                        .ok_or_else(observation_failed)?,
                )
                .map_err(|_| observation_failed())?;
            if reply["content"]["length"] != block.len()
                || at + block.len() as u64 > size
                || (block.is_empty() && at != size)
            {
                return Err(observation_failed());
            }
            bytes.extend(block);
            if bytes.len() as u64 == size {
                if hex::encode(Sha256::digest(&bytes)) != sha {
                    return Err(observation_failed());
                }
                return Ok(Some(bytes));
            }
        }
    }

    /// Check that the retained manifest's files still match their admitted bytes and guest metadata.
    pub(super) async fn managed_file(
        &self,
        seed_item: &Value,
        manifest: &Value,
        sha: &str,
    ) -> Result<bool> {
        let path = seed_item["path"].as_str().ok_or_else(observation_failed)?;
        let expected = json!({"sha256":sha,"uid":seed_item["uid"],"gid":seed_item["gid"],"mode":seed_item["mode"]});
        if manifest["files"][path] != expected {
            return Ok(false);
        }
        let held = self.read("file.read", path, json!({})).await?;
        Ok(held["state"] == "present"
            && held["type"] == "file"
            && ["sha256", "uid", "gid", "mode"]
                .iter()
                .all(|key| held[*key] == expected[*key]))
    }

    /// Stock records the canonical parent and the immediate target leaf, even when
    /// that leaf is itself a symlink. Resolve it separately when checking the final file.
    async fn recorded_link_matches(&self, path: &str, recorded: &Value) -> Result<bool> {
        let held = self
            .read("file.read", path, json!({"entries":{"limit":1}}))
            .await?;
        if held["state"] != "present"
            || held["type"] != "symlink"
            || held["listing"]["state"] != "target"
        {
            return Ok(false);
        }
        let target = held["listing"]["target"]
            .as_str()
            .ok_or_else(observation_failed)?;
        let Some((parent, leaf)) = link_parent(path, target) else {
            return Ok(false);
        };
        let Some(parent) = self.resolve(&parent).await? else {
            return Ok(false);
        };
        Ok(recorded == &json!(format!("{}/{leaf}", parent.trim_end_matches('/'))))
    }

    /// Verify the instruction folder's held bytes and Unix readability exactly as the stock seed writer does.
    pub(super) async fn instruction_folder(
        &self,
        seed_item: &Value,
        manifest: &Value,
    ) -> Result<bool> {
        use std::collections::BTreeMap;

        let base = seed_item["path"].as_str().ok_or_else(observation_failed)?;
        let files = seed_item["files"]
            .as_array()
            .ok_or_else(observation_failed)?;
        let expected = files
            .iter()
            .map(|file| {
                let path = file["path"].as_str().ok_or_else(observation_failed)?;
                let bytes = file["content"].as_str().ok_or_else(observation_failed)?;
                Ok((
                    path.to_owned(),
                    hex::encode(Sha256::digest(bytes.as_bytes())),
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let captured = &manifest["folders"][base];
        if expected.len() != files.len()
            || captured["skills"] != true
            || captured["files"] != json!(expected)
        {
            return Ok(false);
        }
        let mut pending = vec![String::new()];
        let mut found = BTreeMap::new();
        let mut skills = false;
        while let Some(relative) = pending.pop() {
            let path = if relative.is_empty() {
                base.to_owned()
            } else {
                format!("{base}/{relative}")
            };
            let Some(names) = self.entries(&path).await? else {
                return Ok(false);
            };
            for name in names {
                let child = if relative.is_empty() {
                    name.clone()
                } else {
                    format!("{relative}/{name}")
                };
                let absolute = format!("{base}/{child}");
                let meta = self
                    .read(
                        "file.stat",
                        &absolute,
                        json!({"revision":true,"permissions":true}),
                    )
                    .await?;
                let mode = meta["permissions"]["mode"]
                    .as_str()
                    .and_then(|mode| u32::from_str_radix(mode, 8).ok());
                if meta["permissions"]["access_acl"] != false
                    || meta["permissions"]["default_acl"] != false
                {
                    return Ok(false);
                }
                match meta["kind"].as_str() {
                    Some("directory") if mode.is_some_and(|mode| mode & 0o555 == 0o555) => {
                        skills |= child == ".skills";
                        pending.push(child);
                    }
                    Some("file") if mode.is_some_and(|mode| mode & 0o444 == 0o444) => {
                        let observed = self.read("file.read", &absolute, json!({})).await?;
                        let Some(sha) = observed["sha256"].as_str() else {
                            return Ok(false);
                        };
                        if expected.get(&child).is_none_or(|expected| expected != sha) {
                            return Ok(false);
                        }
                        found.insert(child, sha.to_owned());
                    }
                    _ => return Ok(false),
                }
            }
        }
        let root = self
            .read(
                "file.stat",
                base,
                json!({"revision":true,"permissions":true}),
            )
            .await?;
        let traversable = root["permissions"]["mode"]
            .as_str()
            .and_then(|mode| u32::from_str_radix(mode, 8).ok())
            .is_some_and(|mode| mode & 0o555 == 0o555);
        Ok(skills
            && found == expected
            && root["kind"] == "directory"
            && traversable
            && root["permissions"]["access_acl"] == false
            && root["permissions"]["default_acl"] == false)
    }

    /// Resolve guest symlinks using one bounded observation per path component. The
    /// Node only returns the stored target of a link, so absolute targets stay in the guest.
    pub(super) async fn resolve(&self, absolute: &str) -> Result<Option<String>> {
        if !absolute.starts_with('/') {
            return Err(observation_failed());
        }
        let mut unresolved: VecDeque<String> = absolute
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        let mut resolved = Vec::new();
        let mut links = 0;
        while let Some(component) = unresolved.pop_front() {
            match component.as_str() {
                "." => continue,
                ".." => {
                    resolved.pop();
                    continue;
                }
                _ if !one_component(&component) => return Err(observation_failed()),
                _ => {}
            }
            resolved.push(component);
            let path = "/".to_owned() + &resolved.join("/");
            let reply = self
                .read("file.read", &path, json!({"entries": {"limit": 1}}))
                .await?;
            if reply["state"] == "absent" {
                return Ok(None);
            }
            if reply["state"] != "present" {
                return Err(observation_failed());
            }
            if reply["type"] != "symlink" {
                continue;
            }
            let target = reply["listing"]["target"]
                .as_str()
                .ok_or_else(observation_failed)?;
            links += 1;
            if links > LINK_LIMIT || target.is_empty() {
                return Err(observation_failed());
            }
            resolved.pop();
            if target.starts_with('/') {
                resolved.clear();
            }
            for part in target.split('/').rev().filter(|part| !part.is_empty()) {
                unresolved.push_front(part.to_owned());
            }
        }
        Ok(Some("/".to_owned() + &resolved.join("/")))
    }

    async fn points_to_directory(&self, path: &str) -> Result<bool> {
        match self.resolve(path).await? {
            Some(target) => Ok(self.revision(&target).await?.kind == "directory"),
            None => Ok(false),
        }
    }
}

/// A serialized continuation, committed before a Gateway delivery schedules another page.
#[derive(Deserialize, serde::Serialize)]
pub(super) struct FingerprintCursor {
    hash: String,
    work: Vec<FingerprintWork>,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(tag = "read", rename_all = "snake_case")]
enum FingerprintWork {
    Workspace {
        relative: String,
        after: Option<String>,
        children: Vec<String>,
    },
    Indexes {
        after: Option<String>,
    },
    Index {
        name: String,
        path: String,
        after: Option<String>,
    },
}

impl FingerprintCursor {
    pub(super) fn new(resolved_phpactor: &str, resolved_php: &str, root: &str) -> Self {
        use sha2::digest::common::hazmat::SerializableState as _;
        let mut digest = Sha256::new();
        digest.update(stock_header(resolved_phpactor, resolved_php, root));
        Self {
            hash: hex::encode(digest.serialize()),
            work: vec![
                FingerprintWork::Indexes { after: None },
                FingerprintWork::Workspace {
                    relative: String::new(),
                    after: None,
                    children: Vec::new(),
                },
            ],
        }
    }

    /// The bounded unit is one page. Workspace children are deferred until every file
    /// in their parent has been hashed, preserving stock os.walk order across pages.
    pub(super) async fn advance(
        &mut self,
        observer: &Observer<'_>,
        root: &str,
        indexes: &str,
    ) -> Result<Option<String>> {
        use sha2::digest::common::hazmat::{SerializableState, SerializedState};

        let checkpoint = hex::decode(&self.hash).map_err(|_| observation_failed())?;
        let checkpoint: SerializedState<Sha256> = checkpoint
            .as_slice()
            .try_into()
            .map_err(|_| observation_failed())?;
        let mut digest = Sha256::deserialize(&checkpoint).map_err(|_| observation_failed())?;
        let Some(task) = self.work.pop() else {
            return Ok(Some(hex::encode(digest.finalize())));
        };
        match task {
            FingerprintWork::Workspace {
                relative,
                after,
                mut children,
            } => {
                let path = if relative.is_empty() {
                    root.to_owned()
                } else {
                    format!("{root}/{relative}")
                };
                if after.is_none() {
                    let current = observer.revision(&path).await?;
                    if current.kind != "directory" {
                        return Err(observation_failed());
                    }
                    let label = if relative.is_empty() { "." } else { &relative };
                    digest.update(format!("d {label} {}\n", current.change_time()));
                }
                let (names, more) = observer
                    .page(&path, after.as_deref(), 8)
                    .await?
                    .ok_or_else(observation_failed)?;
                for name in &names {
                    if relative.is_empty() && name == ".git" {
                        continue;
                    }
                    let child = format!("{path}/{name}");
                    let record = observer.revision(&child).await?;
                    let child_relative = if relative.is_empty() {
                        name.clone()
                    } else {
                        format!("{relative}/{name}")
                    };
                    if record.kind == "directory" {
                        children.push(child_relative);
                    } else if (name.ends_with(".php") || name.ends_with(".phar"))
                        && !(record.kind == "symlink"
                            && observer.points_to_directory(&child).await?)
                    {
                        digest.update(format!(
                            "f {child_relative} {} {}\n",
                            record.change_time(),
                            record.size
                        ));
                    }
                }
                if more {
                    self.work.push(FingerprintWork::Workspace {
                        relative,
                        after: names.last().cloned(),
                        children,
                    });
                } else {
                    self.work.extend(children.into_iter().rev().map(|relative| {
                        FingerprintWork::Workspace {
                            relative,
                            after: None,
                            children: Vec::new(),
                        }
                    }));
                }
            }
            FingerprintWork::Indexes { after } => {
                let Some((names, more)) = observer.page(indexes, after.as_deref(), 4).await? else {
                    self.hash = hex::encode(digest.serialize());
                    return Ok(Some(hex::encode(digest.finalize())));
                };
                if more {
                    self.work.push(FingerprintWork::Indexes {
                        after: names.last().cloned(),
                    });
                }
                for name in names.into_iter().rev() {
                    let path = format!("{indexes}/{name}");
                    let record = observer.revision(&path).await?;
                    let path = match record.kind.as_str() {
                        "directory" => path,
                        "symlink" => match observer.resolve(&path).await? {
                            Some(resolved)
                                if observer.revision(&resolved).await?.kind == "directory" =>
                            {
                                resolved
                            }
                            _ => continue,
                        },
                        _ => continue,
                    };
                    self.work.push(FingerprintWork::Index {
                        name,
                        path,
                        after: None,
                    });
                }
            }
            FingerprintWork::Index { name, path, after } => {
                let (names, more) = observer
                    .page(&path, after.as_deref(), 8)
                    .await?
                    .ok_or_else(observation_failed)?;
                for stamp in &names {
                    if stamp.starts_with("timestamp.") {
                        let time = observer
                            .revision(&format!("{path}/{stamp}"))
                            .await?
                            .change_time();
                        digest.update(format!("i {name}/{stamp} {time}\n"));
                    }
                }
                if more {
                    self.work.push(FingerprintWork::Index {
                        name,
                        path,
                        after: names.last().cloned(),
                    });
                }
            }
        }
        self.hash = hex::encode(digest.serialize());
        Ok(self.work.is_empty().then(|| hex::encode(digest.finalize())))
    }
}

/// The qualified path retains every stock-managed seed resource. Inputs outside
/// this scope need the stock seed writer before the Rust plan can be selected.
pub(super) async fn qualified_seed(
    observer: &Observer<'_>,
    container: &Value,
    manifest: &Value,
    ca: &str,
    ca_subject_hash: &str,
    phase: &mut &'static str,
) -> Result<bool> {
    let Some(items) = container["seed_files"].as_array() else {
        return Ok(false);
    };
    if manifest["version"] != 1
        || manifest["services_digest"] != container["services_digest"]
        || !manifest["workspace_clean"].is_boolean()
        || container["processes"] != json!([])
        || container["mail_units"] != json!([])
        || !manifest["units"].is_array()
    {
        return Ok(false);
    }
    *phase = "node_store";
    let marker = observer
        .read(
            "file.read",
            "/var/lib/orbit/vite-plus-home/.seed-refresh-required",
            json!({}),
        )
        .await?;
    if marker["state"] != "absent" {
        return Ok(false);
    }
    *phase = "node_root_ca";
    let host_ca = super::instance_php_index::read(
        observer.id,
        observer.node,
        "file.read",
        json!({"path":"/etc/orbit/agent/ca.pem"}),
    )
    .await?;
    let ca_digest = hex::encode(Sha256::digest(ca.as_bytes()));
    if host_ca["state"] != "present"
        || host_ca["sha256"] != ca_digest
        || ca_subject_hash.len() != 8
        || !ca_subject_hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Ok(false);
    }
    for item in items {
        let Some(fields) = item.as_object().filter(|fields| fields.len() == 1) else {
            return Ok(false);
        };
        let (kind, item) = fields.iter().next().ok_or_else(observation_failed)?;
        let held = match kind.as_str() {
            "file" => {
                *phase = "seed_files";
                let content = item["content"].as_str().ok_or_else(observation_failed)?;
                observer
                    .managed_file(
                        item,
                        manifest,
                        &hex::encode(Sha256::digest(content.as_bytes())),
                    )
                    .await?
            }
            "folder" => {
                *phase = "instruction_folder";
                observer.instruction_folder(item, manifest).await?
            }
            "link" => {
                *phase = "instruction_links";
                let path = item["path"].as_str().ok_or_else(observation_failed)?;
                let target = item["target"].as_str().ok_or_else(observation_failed)?;
                let resolved = observer.resolve(target).await?;
                observer
                    .recorded_link_matches(path, &manifest["links"][path])
                    .await?
                    && resolved.is_some()
                    && observer.resolve(path).await? == resolved
            }
            "trust" => {
                *phase = "guest_trust";
                let path = item["path"].as_str().ok_or_else(observation_failed)?;
                let folder = item["hash_directory"]
                    .as_str()
                    .ok_or_else(observation_failed)?;
                let name = path
                    .rsplit('/')
                    .next()
                    .and_then(|leaf| leaf.strip_suffix(".crt"))
                    .ok_or_else(observation_failed)?;
                let named = format!("{folder}/{name}.pem");
                let hash_link = format!("{folder}/{ca_subject_hash}.0");
                let bundle = format!("{folder}/ca-certificates.crt");
                let bundles = observer
                    .bounded_bytes(&bundle, 1024 * 1024 - 1)
                    .await?
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .map(|text| cert_hashes(&text));
                observer.managed_file(item, manifest, &ca_digest).await?
                    && observer.resolve(&named).await?.as_deref() == Some(path)
                    && observer.resolve(&hash_link).await?.as_deref() == Some(path)
                    && observer
                        .recorded_link_matches(&named, &manifest["links"][&named])
                        .await?
                    && observer
                        .recorded_link_matches(&hash_link, &manifest["links"][&hash_link])
                        .await?
                    && bundles.is_some_and(|bundles| {
                        !bundles.is_empty()
                            && cert_hashes(ca).is_subset(&bundles)
                            && manifest["bundles"][&bundle] == json!(bundles)
                    })
            }
            "nss" => {
                *phase = "guest_nss";
                nss_held(observer, item, manifest).await?
            }
            _ => false,
        };
        if !held {
            return Ok(false);
        }
    }
    *phase = "seed_units";
    Ok(manifest["units"] == json!(purge_units(observer).await?))
}

async fn nss_held(observer: &Observer<'_>, item: &Value, manifest: &Value) -> Result<bool> {
    let path = item["path"].as_str().ok_or_else(observation_failed)?;
    let home = item["home"].as_str().ok_or_else(observation_failed)?;
    let package = item["library"].as_str().ok_or_else(observation_failed)?;
    let status = observer
        .bounded_bytes("/var/lib/dpkg/status", 1024 * 1024 - 1)
        .await?
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(observation_failed)?;
    let version = package_version(&status, package);
    let held = observer.bounded_bytes(path, 64 * 1024).await?;
    if let Some(version) = version.filter(|version| item["version"] == *version) {
        if observer.entries(home).await?.is_some() {
            let rule = item["entry"]
                .as_str()
                .and_then(|entry| entry.lines().next())
                .ok_or_else(observation_failed)?;
            let held = held
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .ok_or_else(observation_failed)?;
            let lines = held.lines().collect::<Vec<_>>();
            return Ok(lines.contains(&rule)
                && manifest["nss"][path] == json!({"lines":lines,"version":version}));
        }
    }
    match held {
        None => Ok(manifest["nss"][path].is_null()),
        Some(held) => {
            let held = std::str::from_utf8(&held).map_err(|_| observation_failed())?;
            Ok(manifest["nss"][path]
                == json!({"lines":held.lines().collect::<Vec<_>>(),"version":version}))
        }
    }
}

fn package_version<'a>(status: &'a str, package: &str) -> Option<&'a str> {
    status.split("\n\n").find_map(|stanza| {
        let field = |key| stanza.lines().find_map(|line| line.strip_prefix(key));
        (field("Package: ") == Some(package)
            && field("Architecture: ") == Some("amd64")
            && field("Status: ") == Some("install ok installed"))
        .then(|| field("Version: "))
        .flatten()
    })
}

fn cert_hashes(pem: &str) -> std::collections::BTreeSet<String> {
    pem.split("-----BEGIN CERTIFICATE-----")
        .skip(1)
        .filter_map(|cert| cert.split_once("-----END CERTIFICATE-----"))
        .map(|(body, _)| {
            hex::encode(Sha256::digest(
                body.split_whitespace().collect::<String>().as_bytes(),
            ))
        })
        .collect()
}

async fn purge_units(observer: &Observer<'_>) -> Result<Vec<String>> {
    let mut units = Vec::new();
    for (index, folder) in [
        "/etc/systemd/system/multi-user.target.wants",
        "/etc/systemd/system",
        "/etc/orbit/processes",
        "/etc/systemd/system/sockets.target.wants",
        "/etc/systemd/system/timers.target.wants",
        "/etc/orbit/schedules",
    ]
    .into_iter()
    .enumerate()
    {
        for name in observer.entries(folder).await?.unwrap_or_default() {
            let matches = match index {
                0 => {
                    name.starts_with("orbit-")
                        && name.ends_with(".service")
                        && name != "orbit-inner-fleet-tunnel.service"
                }
                1 => {
                    (name.starts_with("orbit-process-") && name.ends_with(".service"))
                        || (name.starts_with("orbit-schedule-")
                            && (name.ends_with(".service") || name.ends_with(".timer")))
                        || name.starts_with("orbit-node-service-")
                }
                2 => true,
                3 => name.starts_with("orbit-node-service-"),
                4 => name.starts_with("orbit-schedule-") && name.ends_with(".timer"),
                _ => name.ends_with(".sh") || name.ends_with(".complete"),
            };
            if matches {
                units.push(format!("{folder}/{name}"));
            }
            // This qualification only retains defaults with no mail sockets to record.
            if index == 3 && name.starts_with("orbit-mail-") && name.ends_with(".socket") {
                return Err(observation_failed());
            }
        }
    }
    Ok(units)
}

fn link_parent(path: &str, target: &str) -> Option<(String, String)> {
    let destination = if target.starts_with('/') {
        target.to_owned()
    } else {
        format!("{}/{target}", path.rsplit_once('/')?.0)
    };
    let (parent, leaf) = destination.rsplit_once('/')?;
    one_component(leaf).then(|| {
        (
            if parent.is_empty() {
                "/".to_owned()
            } else {
                parent.to_owned()
            },
            leaf.to_owned(),
        )
    })
}

fn one_component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.contains(['/', '\0', '\n'])
        && ![".", ".."].contains(&name)
}

fn observation_failed() -> laravel::Error {
    fail("instance.php_index_observation_failed")
}

/// Python json.dumps for three strings uses separators with a space and ASCII unicode escapes.
fn stock_header(phpactor: &str, php: &str, root: &str) -> String {
    let literal = |value: &str| {
        let json = json!(value).to_string();
        let mut ascii = String::new();
        for unit in json.encode_utf16() {
            if unit < 127 {
                ascii.push(char::from(unit as u8));
            } else {
                let _ = write!(ascii, "\\u{unit:04x}");
            }
        }
        ascii
    };
    format!(
        "[{}, {}, {}]",
        literal(phpactor),
        literal(php),
        literal(root)
    )
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub(super) name: String,
    pub(super) created_at: String,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
pub(super) struct Promotion {
    // The snapshots as observed after a settled take or during recovery, persisted
    // before scheduling either mutation.
    pub(super) staged: Snapshot,
    pub(super) old: Option<Snapshot>,
    pub(super) name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PromotionStep<'a> {
    Delete(&'a Snapshot),
    Rename(&'a Snapshot, &'a str),
    Promoted,
}

impl Promotion {
    pub(super) fn next<'a>(&'a self, snapshots: &[Snapshot]) -> Result<PromotionStep<'a>> {
        let find = |name| snapshots.iter().find(|snapshot| snapshot.name == name);
        let stage = find(self.staged.name.as_str());
        let target = find(self.name.as_str());
        if stage.is_none()
            && target.is_some_and(|target| target.created_at == self.staged.created_at)
        {
            return Ok(PromotionStep::Promoted);
        }
        if stage != Some(&self.staged) {
            return Err(fail("instance.php_index_stage_moved"));
        }
        match target {
            None => Ok(PromotionStep::Rename(&self.staged, &self.name)),
            Some(live) if Some(live) == self.old.as_ref() => {
                Ok(PromotionStep::Delete(self.old.as_ref().unwrap()))
            }
            _ => Err(fail("instance.php_index_seed_moved")),
        }
    }
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
pub(super) struct PendingFingerprint {
    pub(super) directory: String,
    staged: String,
    pub(super) path: String,
    pub(super) contents: String,
    pub(super) sha256: String,
}

impl PendingFingerprint {
    pub(super) fn new(home: &str, root: &str, fingerprint: &str) -> Self {
        let directory = format!("{home}/.cache");
        let contents = json!({root: fingerprint}).to_string();
        let sha256 = hex::encode(Sha256::digest(contents.as_bytes()));
        Self {
            staged: format!("{directory}/orbit-php-index.pending.json"),
            path: format!("{directory}/orbit-php-index.json"),
            directory,
            contents,
            sha256,
        }
    }

    pub(super) fn directory_order(&self, at: &Value, uid: u32, gid: u32) -> Value {
        json!({"at": at, "state": "directory", "path": self.directory, "owner": {"uid": uid, "gid": gid, "mode": "0755"}})
    }

    pub(super) fn write_order(&self, at: &Value, uid: u32, gid: u32) -> Value {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        json!({"at": at, "state": "file", "path": self.staged,
            "content": {"blob": {"base64": STANDARD.encode(&self.contents)}},
            "owner": {"uid": uid, "gid": gid, "mode": "0644"}})
    }

    pub(super) fn promote_order(&self, at: &Value, uid: u32, gid: u32) -> Value {
        json!({"at": at, "state": "move", "path": self.path, "staged": self.staged,
            "sha256": self.sha256, "uid": uid, "gid": gid})
    }
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
pub(super) struct Quiescence {
    /// Once the seed block is entered, every one of these units is resumed even
    /// when a stop, take or promotion fails partway.
    pub(super) units: Vec<String>,
}

impl Quiescence {
    pub(super) fn order(&self, at: &Value, unit: &str, running: bool) -> Result<Value> {
        if !self.units.iter().any(|entry| entry == unit) {
            return Err(fail("instance.php_index_unit_outside_plan"));
        }
        let state = if running { "running" } else { "stopped" };
        Ok(json!({"at": at, "strict": true, "unit": unit, "state": state, "budget_ms": 20_000}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_uses_stock_json_spacing_and_unicode_escape() {
        assert_eq!(
            stock_header("/tools/Phpactor", "/runtime/php", "/app/🐘\t"),
            r#"["/tools/Phpactor", "/runtime/php", "/app/\ud83d\udc18\t"]"#
        );
    }

    #[test]
    fn revision_keeps_nanoseconds_before_epoch() {
        let revision = Revision {
            kind: "file".into(),
            ctime_unix_seconds: -1,
            ctime_nanoseconds: 7,
            size: 0,
        };
        assert_eq!(revision.change_time(), -999_999_993);
    }

    #[test]
    fn promotion_uses_the_captured_stage_and_replays_interrupted_delete_or_rename() {
        let old = Snapshot {
            name: "seed-commit".into(),
            created_at: "old-time".into(),
        };
        let next = Snapshot {
            name: "next-commit".into(),
            created_at: "next-time".into(),
        };
        let promotion = Promotion {
            old: Some(old.clone()),
            staged: next.clone(),
            name: old.name.clone(),
        };
        assert_eq!(
            promotion.next(&[old.clone(), next.clone()]).unwrap(),
            PromotionStep::Delete(&old)
        );
        assert_eq!(
            promotion.next(&[next.clone()]).unwrap(),
            PromotionStep::Rename(&next, &old.name)
        );
        let promoted = Snapshot {
            name: old.name.clone(),
            created_at: next.created_at.clone(),
        };
        assert_eq!(
            promotion.next(&[promoted.clone()]).unwrap(),
            PromotionStep::Promoted
        );
        assert!(promotion.next(&[old.clone()]).is_err());
        assert!(promotion.next(&[promoted, next]).is_err());
        assert!(
            promotion
                .next(&[
                    old,
                    Snapshot {
                        name: "next-commit".into(),
                        created_at: "newer-time".into()
                    }
                ])
                .is_err()
        );
    }

    #[test]
    fn captured_fingerprint_orders_publish_the_same_guarded_content() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let stamp = PendingFingerprint::new("/home/agent", "/srv/workspace", "fixed");
        let at = json!({"instance": {"project": "p", "name": "guest"}});
        let directory = stamp.directory_order(&at, 2750, 2750);
        let write = stamp.write_order(&at, 2750, 2750);
        let promote = stamp.promote_order(&at, 2750, 2750);
        let bytes = STANDARD
            .decode(write["content"]["blob"]["base64"].as_str().unwrap())
            .unwrap();
        assert_eq!(
            json!({"state": "directory", "path": "/home/agent/.cache", "at": at,
            "owner": {"uid": 2750, "gid": 2750, "mode": "0755"}}),
            directory
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"/srv/workspace":"fixed"})
        );
        assert_eq!(write["path"], promote["staged"]);
        assert_eq!(promote["state"], "move");
        assert_eq!(promote["sha256"], hex::encode(Sha256::digest(bytes)));
        assert_eq!(promote["path"], "/home/agent/.cache/orbit-php-index.json");
    }

    #[test]
    fn retake_orders_can_resume_the_admitted_units_without_changing_boot_policy() {
        let at = json!({"instance": {"project": "p", "name": "guest"}});
        let quiescence = Quiescence {
            units: vec!["runtime.service".into()],
        };
        assert_eq!(
            quiescence.order(&at, "runtime.service", false).unwrap()["state"],
            "stopped"
        );
        let resume = quiescence.order(&at, "runtime.service", true).unwrap();
        assert_eq!(resume["state"], "running");
        assert!(resume.get("enabled").is_none());
        assert!(quiescence.order(&at, "sibling.service", true).is_err());
    }

    #[test]
    fn retained_trust_bundle_hash_uses_only_the_certificate_body() {
        let cert =
            |body: &str| format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----");
        assert_eq!(
            cert_hashes(&format!("{}\n{}", cert("AB CD"), cert("ABCD"))),
            [hex::encode(Sha256::digest(b"ABCD"))].into_iter().collect()
        );
    }

    #[test]
    fn retained_nss_package_requires_installed_amd64_version() {
        let status = "Package: tools\nStatus: deinstall ok config-files\nArchitecture: amd64\nVersion: 1\n\nPackage: tools\nStatus: install ok installed\nArchitecture: arm64\nVersion: 2\n\nPackage: tools\nStatus: install ok installed\nArchitecture: amd64\nVersion: 3\n";
        assert_eq!(package_version(status, "tools"), Some("3"));
        assert_eq!(package_version(status, "other"), None);
    }

    #[test]
    fn fingerprint_checkpoint_resumes_exact_stock_bytes_after_serialization() {
        use sha2::digest::common::hazmat::{SerializableState, SerializedState};
        let mut cursor = FingerprintCursor::new("/tools/phpactor", "/runtime/php", "/app");
        let checkpoint = hex::decode(&cursor.hash).unwrap();
        let checkpoint: SerializedState<Sha256> = checkpoint.as_slice().try_into().unwrap();
        let mut digest = Sha256::deserialize(&checkpoint).unwrap();
        digest.update(b"d . 100\nf a.php 101 12\n");
        cursor.hash = hex::encode(digest.serialize());

        let saved = serde_json::to_value(cursor).unwrap();
        let cursor: FingerprintCursor = serde_json::from_value(saved).unwrap();
        let checkpoint = hex::decode(&cursor.hash).unwrap();
        let checkpoint: SerializedState<Sha256> = checkpoint.as_slice().try_into().unwrap();
        let mut resumed = Sha256::deserialize(&checkpoint).unwrap();
        resumed.update(b"d child 102\ni app/timestamp.1 103\n");

        let mut stock = Sha256::new();
        stock.update(stock_header("/tools/phpactor", "/runtime/php", "/app"));
        stock.update(b"d . 100\nf a.php 101 12\nd child 102\ni app/timestamp.1 103\n");
        assert_eq!(resumed.finalize(), stock.finalize());
        assert_eq!(cursor.work.len(), 2);
    }

    #[test]
    fn retained_certificate_alias_records_its_immediate_target_leaf() {
        let hash_link = "/etc/ssl/certs/12345678.0";
        let named = "orbit-managed-root-ca.pem";
        assert_eq!(
            link_parent(hash_link, named),
            Some(("/etc/ssl/certs".into(), named.into()))
        );
        assert_eq!(
            link_parent(hash_link, "/usr/local/share/orbit-root.crt"),
            Some(("/usr/local/share".into(), "orbit-root.crt".into()))
        );
        assert_eq!(link_parent(hash_link, "/"), None);
    }
}
