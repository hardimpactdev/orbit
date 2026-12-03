//! Read release selection from the files owned by the Gateway account.
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
};

use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LayoutError {
    InvalidCheckout,
    Unreadable,
}

impl From<io::Error> for LayoutError {
    fn from(_: io::Error) -> Self {
        Self::Unreadable
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Inventory {
    pub(super) containers: bool,
    pub(super) current: Option<String>,
    pub(super) commits: BTreeMap<String, String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum RollbackError {
    InvalidId,
    AlreadyCurrent,
    NotPrepared,
}

impl Inventory {
    pub(super) fn rollback_commit(&self, id: &str) -> Result<&str, RollbackError> {
        if !is_id(id) {
            return Err(RollbackError::InvalidId);
        }

        // The container branch rejects its serving ID before looking up the stopped old release.
        let current = self.current.as_deref() == Some(id);
        if self.containers && current {
            return Err(RollbackError::AlreadyCurrent);
        }
        let commit = self.commits.get(id).ok_or(RollbackError::NotPrepared)?;
        if current {
            return Err(RollbackError::AlreadyCurrent);
        }
        Ok(commit)
    }
}

pub(super) struct Layout {
    checkout: PathBuf,
    uid: u32,
}

impl Layout {
    pub(super) fn new(application: &Path, uid: u32) -> Result<Self, LayoutError> {
        let bytes = application.as_os_str().as_bytes();
        let checkout = application
            .parent()
            .and_then(Path::parent)
            .filter(|checkout| checkout.parent().is_some_and(|base| base != Path::new("/")));
        if !bytes.ends_with(b"/apps/gateway")
            || !application.is_absolute()
            || bytes.contains(&0)
            || bytes.contains(&b'\n')
            || application
                .components()
                .any(|part| part == Component::ParentDir)
        {
            return Err(LayoutError::InvalidCheckout);
        }
        let checkout = checkout.ok_or(LayoutError::InvalidCheckout)?.to_owned();
        Ok(Self { checkout, uid })
    }

    pub(super) fn observe(&self) -> Result<Inventory, LayoutError> {
        let base = self.checkout.parent().ok_or(LayoutError::InvalidCheckout)?;
        let containers = base.join(".orbit/gateway-containers.json");
        if let Some(metadata) = self.owned(&containers)? {
            if !metadata.is_file() || metadata.len() > 4096 {
                return Err(LayoutError::Unreadable);
            }
            return container_inventory(&read_bounded(&containers, 4096)?);
        }

        let releases = base.join("releases");
        let current = match self.owned(&self.checkout)? {
            Some(metadata) if metadata.is_symlink() => {
                let target = fs::read_link(&self.checkout)?;
                let mut absolute_prefix = releases.as_os_str().as_bytes().to_vec();
                absolute_prefix.push(b'/');
                [absolute_prefix.as_slice(), b"releases/"]
                    .into_iter()
                    .find_map(|prefix| {
                        let id = target.as_os_str().as_bytes().strip_prefix(prefix)?;
                        let id = std::str::from_utf8(id).ok()?;
                        is_hex(id, 12).then(|| id.to_owned())
                    })
            }
            _ => None,
        };
        let mut commits = BTreeMap::new();
        if let Some(metadata) = self.owned(&releases)? {
            if !metadata.is_dir() {
                return Err(LayoutError::Unreadable);
            }
            for entry in fs::read_dir(&releases)? {
                let entry = entry?;
                let name = entry.file_name();
                let Some(id) = name.to_str().filter(|name| is_hex(name, 12)) else {
                    continue;
                };
                if !self.owned(&entry.path())?.is_some_and(|meta| meta.is_dir()) {
                    continue;
                }
                let revision = entry.path().join("REVISION");
                let Some(meta) = self.owned(&revision)? else {
                    continue;
                };
                if !meta.is_file() || meta.len() > 128 {
                    continue;
                }
                let bytes = read_bounded(&revision, 128)?;
                let Ok(revision) = std::str::from_utf8(&bytes) else {
                    continue;
                };
                let sha = revision.trim_matches([' ', '\n', '\r', '\t', '\0', '\u{b}']);
                if is_sha(sha) && sha.starts_with(id) {
                    commits.insert(id.to_owned(), sha.to_owned());
                }
            }
        }
        Ok(Inventory {
            containers: false,
            current,
            commits,
        })
    }

    fn owned(&self, path: &Path) -> Result<Option<Metadata>, LayoutError> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.uid() == self.uid => Ok(Some(metadata)),
            Ok(_) => Err(LayoutError::Unreadable),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

pub(super) fn is_id(value: &str) -> bool {
    is_hex(value, 12)
}

pub(super) fn is_sha(value: &str) -> bool {
    is_hex(value, 40)
}

fn is_hex(value: &str, width: usize) -> bool {
    value.len() == width
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, LayoutError> {
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(LayoutError::Unreadable);
    }
    Ok(bytes)
}

fn container_inventory(bytes: &[u8]) -> Result<Inventory, LayoutError> {
    let record: Value = serde_json::from_slice(bytes).map_err(|_| LayoutError::Unreadable)?;
    let fields = record.as_object().ok_or(LayoutError::Unreadable)?;
    let version = record["version"]
        .as_u64()
        .filter(|version| matches!(version, 1 | 2))
        .ok_or(LayoutError::Unreadable)?;
    let live = record["live"]
        .as_str()
        .filter(|sha| is_sha(sha))
        .ok_or(LayoutError::Unreadable)?;
    let old = fields.get("old").ok_or(LayoutError::Unreadable)?;
    let mut commits = BTreeMap::from([(live[..12].to_owned(), live.to_owned())]);
    if !old.is_null() {
        let old = old
            .as_str()
            .filter(|sha| is_sha(sha))
            .ok_or(LayoutError::Unreadable)?;
        if commits
            .insert(old[..12].to_owned(), old.to_owned())
            .is_some()
        {
            return Err(LayoutError::Unreadable);
        }
    }

    if let Some(retired) = fields.get("host_retired").filter(|value| !value.is_null()) {
        let retired = retired.as_bool().ok_or(LayoutError::Unreadable)?;
        if version == 1 && retired && commits.len() != 2 {
            return Err(LayoutError::Unreadable);
        }
    }
    let mut stopped = Vec::new();
    for field in ["earlier", "pending"] {
        if record[field].is_null() {
            continue;
        }
        let sha = record[field]
            .as_str()
            .filter(|sha| is_sha(sha))
            .ok_or(LayoutError::Unreadable)?;
        if commits.values().any(|commit| commit == sha) || stopped.contains(&sha) {
            return Err(LayoutError::Unreadable);
        }
        stopped.push(sha);
    }
    if fields.get("verified").is_some_and(|verified| {
        verified
            .as_array()
            .is_none_or(|commits| commits.iter().any(|sha| !sha.as_str().is_some_and(is_sha)))
    }) || (!record["engine"].is_null() && record["engine"] != "container")
    {
        return Err(LayoutError::Unreadable);
    }

    Ok(Inventory {
        containers: true,
        current: Some(live[..12].to_owned()),
        commits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn host_observation_requires_an_owned_revision_matching_the_release_id() {
        let repo = tempfile::tempdir().unwrap();
        let checkout = repo.path().join("current");
        let releases = repo.path().join("releases");
        let sha = "a".repeat(40);
        let id = &sha[..12];
        fs::create_dir_all(releases.join(id)).unwrap();
        fs::write(releases.join(id).join("REVISION"), format!("{sha}\n")).unwrap();
        fs::create_dir(releases.join("bbbbbbbbbbbb")).unwrap();
        fs::write(releases.join("bbbbbbbbbbbb/REVISION"), &sha).unwrap();
        symlink(format!("releases/{id}"), &checkout).unwrap();
        let uid = fs::metadata(repo.path()).unwrap().uid();
        let layout = Layout::new(&checkout.join("apps/gateway"), uid).unwrap();
        assert_eq!(
            layout.observe().unwrap(),
            Inventory {
                containers: false,
                current: Some(id.to_owned()),
                commits: BTreeMap::from([(id.to_owned(), sha.clone())])
            },
        );
        let other_user = Layout::new(&checkout.join("apps/gateway"), uid ^ 1).unwrap();
        assert_eq!(other_user.observe(), Err(LayoutError::Unreadable));
    }

    #[test]
    fn container_observation_only_offers_live_and_old_for_admission() {
        let live = "a".repeat(40);
        let old = "b".repeat(40);
        let earlier = "c".repeat(40);
        let record = serde_json::json!({"version":2,"live":live,"old":old,"earlier":earlier,"verified":[live, old]});
        let inventory = container_inventory(record.to_string().as_bytes()).unwrap();
        assert!(inventory.containers);
        assert_eq!(inventory.current.as_deref(), Some("aaaaaaaaaaaa"));
        assert_eq!(inventory.commits.len(), 2);
        assert_eq!(
            inventory.rollback_commit("aaaaaaaaaaaa"),
            Err(RollbackError::AlreadyCurrent)
        );
        assert_eq!(inventory.rollback_commit("bbbbbbbbbbbb"), Ok(old.as_str()));
        assert_eq!(
            inventory.rollback_commit("cccccccccccc"),
            Err(RollbackError::NotPrepared)
        );
        assert_eq!(
            inventory.rollback_commit("BBBBBBBBBBBB"),
            Err(RollbackError::InvalidId)
        );
        let duplicate = serde_json::json!({"version":2,"live":live,"old":old,"pending":old});
        assert_eq!(
            container_inventory(duplicate.to_string().as_bytes()),
            Err(LayoutError::Unreadable)
        );
    }
}
