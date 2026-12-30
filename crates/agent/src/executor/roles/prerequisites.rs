//! Protect host paths claimed by a role before running its steps.

use std::{fs, io::ErrorKind, os::unix::fs::MetadataExt, path::Path};

use orbit_host::{NodeSystem, System};
use orbit_proto::ActionError;

use super::{Owned, Step};
use orbit_agent_tools::{ToolError, release};

pub(super) fn conflict(detail: impl std::fmt::Display) -> ActionError {
    ActionError::coded("role.prerequisite_conflict", detail)
}

pub(super) fn release_error(error: ToolError) -> ActionError {
    match error.code {
        "tool.release_destination_unmanaged" | "tool.package_already_installed" => {
            conflict(error.detail)
        }
        _ => ActionError::from(error.to_string()),
    }
}

enum Kind {
    File,
    Directory,
    Link,
}

fn check_path(path: &str, kind: Kind, owner: &Owned) -> Result<(), ActionError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) if e.kind() == ErrorKind::NotADirectory => {
            return Err(conflict(format_args!(
                "{path}: an ancestor is not a directory"
            )));
        }
        Err(e) => return Err(format!("stat {path}: {e}").into()),
    };
    let (matches, expected) = match kind {
        Kind::File => (meta.is_file(), "regular file"),
        Kind::Directory => (meta.is_dir(), "directory"),
        Kind::Link => (meta.file_type().is_symlink(), "symlink"),
    };
    if !matches {
        return Err(conflict(format_args!("{path} is not a {expected}")));
    }
    let system = NodeSystem::new();
    if system.user(&owner.owner).ok() != Some(meta.uid())
        || system.group(&owner.group).ok() != Some(meta.gid())
    {
        return Err(conflict(format_args!(
            "{path} is owned by {}:{}, expected {}:{}",
            meta.uid(),
            meta.gid(),
            owner.owner,
            owner.group
        )));
    }
    Ok(())
}

/// Checks the paths this role run can replace before it changes the host.
pub(super) fn check_paths(steps: &[Step]) -> Result<(), ActionError> {
    for step in steps {
        match step {
            Step::Dir(o) => check_path(&o.path, Kind::Directory, o)?,
            Step::File { owned, check, .. } => {
                check_path(&owned.path, Kind::File, owned)?;
                if check.is_some() {
                    check_path(&format!("{}.new", owned.path), Kind::File, owned)?;
                }
            }
            Step::KeyFile { owned, .. } | Step::Sysctl { owned, .. } => {
                check_path(&owned.path, Kind::File, owned)?;
            }
            Step::DropIn { owned, .. } => {
                if let Some(parent) = Path::new(&owned.path).parent().and_then(Path::to_str) {
                    check_path(parent, Kind::Directory, &Owned::root(parent, 0o755))?;
                }
                check_path(&owned.path, Kind::File, owned)?;
            }
            Step::MailpitBind(bind) => check_path(&bind.file.path, Kind::File, &bind.file)?,
            Step::Link { path, .. } => check_path(path, Kind::Link, &Owned::root(path, 0o777))?,
            Step::Fetch { dest, .. } | Step::FetchConnServer { dest, .. } => {
                let owner = Owned::root(dest, 0o644);
                check_path(dest, Kind::File, &owner)?;
            }
            Step::RuntimeTool(tool) => tool.input().1.check_destination().map_err(conflict)?,
            Step::RuntimeAgentCli { archive, .. } => {
                archive.check_destination().map_err(conflict)?;
            }
            Step::RuntimeRelease {
                language,
                minor,
                version,
                arch,
                archive,
                ..
            } => match archive {
                Some(archive) => archive.check_destination().map_err(conflict)?,
                None => {
                    return Err(conflict(super::runtime::missing_pin_error(
                        *language, minor, version, *arch,
                    )));
                }
            },
            Step::CaddyBinary { package, .. } => package.check_destination().map_err(conflict)?,
            Step::IncusInstall { packages, .. } => {
                for package in [&packages.vm, &packages.base, &packages.client] {
                    package.check_destination().map_err(conflict)?;
                }
            }
            Step::Release {
                prefix,
                package,
                source,
                ..
            } => {
                let layout = release::layout(Path::new("/"), prefix, package, source);
                release::check_destination(&layout, source).map_err(release_error)?;
            }
            _ => {}
        }
    }
    Ok(())
}
