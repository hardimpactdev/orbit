use std::{path::Path, sync::Mutex};

use anyhow::{Result, bail};
use serde_json::json;
use tokio::io::AsyncWriteExt;

use super::{
    Backend, Entry, EntryKind, InstanceRef, Profiles, SYSTEMD, SnapshotCopy, old_units, run,
    selected,
};
use crate::project_import::Plan;

fn system_entries() -> Vec<Entry> {
    [
        ("t3.service", EntryKind::File),
        ("t3.service.d", EntryKind::Directory),
        ("syslog.service", EntryKind::Symlink),
        ("multi-user.target.wants", EntryKind::Directory),
        ("timers.target.d", EntryKind::Directory),
        ("orbit-mail-1025.socket", EntryKind::File),
        ("ctrl-alt-del.target", EntryKind::Symlink),
        ("some-special-entry", EntryKind::Other),
    ]
    .into_iter()
    .map(|(name, kind)| Entry {
        name: name.into(),
        kind,
    })
    .collect()
}

#[test]
fn old_unit_selection_preserves_image_links_and_unrelated_dropins() {
    let entries = system_entries();
    let (units, dropins) = old_units(&entries);
    assert_eq!(units, ["orbit-mail-1025.socket", "t3.service"]);
    assert_eq!(dropins, ["t3.service.d"]);
}

#[derive(Default)]
struct Fake {
    events: Mutex<Vec<String>>,
    fail: Option<&'static str>,
}

impl Fake {
    fn record(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }
}

impl Backend for Fake {
    async fn copy_snapshot(&self, copy: &SnapshotCopy<'_>) -> Result<()> {
        assert_eq!(
            copy.source,
            InstanceRef {
                project: "orbit-instances",
                name: "instance-27"
            }
        );
        assert_eq!(copy.snapshot, "seed-123abc");
        assert_eq!(copy.pool, "orbit-tasks");
        assert_eq!(copy.profiles, Profiles::None);
        check_staging(&copy.staging);
        self.record("copy");
        if self.fail == Some("copy") {
            bail!("copy failed after creating staging");
        }
        Ok(())
    }

    async fn devices(&self, staging: &InstanceRef<'_>) -> Result<Vec<String>> {
        check_staging(staging);
        self.record("devices");
        Ok(vec!["root".into(), "eth0".into(), "runtime".into()])
    }

    async fn remove_device(&self, staging: &InstanceRef<'_>, device: &str) -> Result<()> {
        check_staging(staging);
        self.record(format!("remove device {device}"));
        Ok(())
    }

    async fn entries(&self, staging: &InstanceRef<'_>, path: &str) -> Result<Vec<Entry>> {
        check_staging(staging);
        self.record(format!("list {path}"));
        Ok(match path {
            SYSTEMD => system_entries(),
            "/etc/systemd/system/t3.service.d" => vec![Entry {
                name: "override.conf".into(),
                kind: EntryKind::File,
            }],
            "/etc/systemd/system/multi-user.target.wants" => vec![
                Entry {
                    name: "t3.service".into(),
                    kind: EntryKind::Symlink,
                },
                Entry {
                    name: "networkd.service".into(),
                    kind: EntryKind::Symlink,
                },
            ],
            _ => panic!("unexpected listing {path}"),
        })
    }

    async fn remove_file(&self, staging: &InstanceRef<'_>, path: &str) -> Result<()> {
        check_staging(staging);
        self.record(format!("remove {path}"));
        Ok(())
    }

    async fn export_instance(
        &self,
        staging: &InstanceRef<'_>,
        output: &mut tokio::fs::File,
    ) -> Result<()> {
        check_staging(staging);
        self.record("archive");
        output.write_all(b"archive bytes").await?;
        if self.fail == Some("archive") {
            bail!("archive failed");
        }
        Ok(())
    }

    async fn delete_staging(&self, staging: &InstanceRef<'_>) -> Result<()> {
        check_staging(staging);
        self.record("clean staging");
        if self.fail == Some("cleanup") {
            bail!("staging could not be removed");
        }
        Ok(())
    }
}

fn check_staging(staging: &InstanceRef<'_>) {
    assert_eq!(staging.project, "default");
    assert!(staging.name.starts_with("orbit-import-"));
}

fn plan() -> Plan {
    serde_json::from_value(json!({"read_at":"2026-12-08T10:00:00Z","projects":[
        {
            "slug":"dlf","project":{"slug":"dlf","name":"DLF","type":"laravel-app"},
            "setup_steps":[],"dev_deploy_steps":[],"processes":[],"gaps":[],
            "default":{"mode":"adopt","old_instance_id":27,"seed_commit":"123abc","snapshot":"seed-123abc","domains":[]}
        },
        {
            "slug":"other","project":{"slug":"other","name":"Other","type":"laravel-app"},
            "setup_steps":[],"dev_deploy_steps":[],"processes":[],"gaps":[],
            "default":{"mode":"fresh","domains":[]}
        }
    ]})).unwrap()
}

#[tokio::test]
async fn export_copies_only_selected_adopted_seeds_and_cleans_the_staging_copy() {
    use std::os::unix::fs::PermissionsExt;

    let plan = plan();
    let backend = Fake::default();
    let temp = tempfile::tempdir().unwrap();
    let archives = temp.path().join("archives");
    selected(&backend, &plan, &archives, &["other".into()])
        .await
        .unwrap();
    assert!(backend.events.lock().unwrap().is_empty());
    assert!(!archives.exists());

    selected(&backend, &plan, &archives, &[]).await.unwrap();
    assert_eq!(
        std::fs::read(archives.join("dlf.tar.zst")).unwrap(),
        b"archive bytes"
    );
    assert_eq!(
        std::fs::metadata(archives.join("dlf.tar.zst"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(!archives.join("other.tar.zst").exists());
    assert_eq!(
        *backend.events.lock().unwrap(),
        [
            "copy",
            "devices",
            "remove device eth0",
            "remove device runtime",
            "list /etc/systemd/system",
            "list /etc/systemd/system/t3.service.d",
            "remove /etc/systemd/system/t3.service.d/override.conf",
            "remove /etc/systemd/system/t3.service.d",
            "list /etc/systemd/system/multi-user.target.wants",
            "remove /etc/systemd/system/multi-user.target.wants/t3.service",
            "remove /etc/systemd/system/orbit-mail-1025.socket",
            "remove /etc/systemd/system/t3.service",
            "archive",
            "clean staging",
        ]
    );
}

#[tokio::test]
async fn export_cleans_failed_staging_and_keeps_previous_archive() {
    let plan = plan();
    for failure in ["copy", "archive", "cleanup"] {
        let backend = Fake {
            fail: Some(failure),
            ..Fake::default()
        };
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dlf.tar.zst");
        std::fs::write(&path, "previous complete archive").unwrap();

        let error = selected(&backend, &plan, temp.path(), &[])
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "export dlf");
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "previous complete archive"
        );
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
        assert_eq!(
            backend.events.lock().unwrap().last().unwrap(),
            "clean staging"
        );
    }
}

#[test]
fn cli_boundary_reports_the_missing_typed_backend_for_adopted_seeds() {
    let plan = plan();
    let dir = Path::new("unused");
    run(&plan, dir, &["other".into()]).unwrap();
    let error = run(&plan, dir, &["dlf".into()]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("typed snapshot copy, file and backup support")
    );
}
