//! The executor's self-protection: no Node file order acts on the executor's own configuration folder, where the Node's link
//! policy ([`crate::policy`]) lives, or on anything under it. The folder is the executor's own, named by its system
//! ([`crate::System::own_config`]); no order names it.
//!
//! An order's path is refused when, as spelled or resolved through every link on the way and a final link, it is the folder
//! or under it. An order that also acts below its path (a recursive removal, a tree of access lists) is refused when the
//! folder is under that path too. The check runs before any change.

use std::path::{Path, PathBuf};

use crate::{Failure, System};

/// The failure of an order that would act on the executor's own configuration.
pub(crate) const CODE: &str = "host.own_config";

/// What an order acts on at its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reach {
    /// The path alone.
    Path,
    /// The path and everything under it: a recursive removal, a tree of access lists.
    Below,
}

/// `Ok` unless `path`, a Node path from an order, is or resolves into the executor's own configuration folder, or, when the
/// order reaches [`Reach::Below`] it, holds that folder.
pub(crate) fn outside(system: &impl System, path: &str, reach: Reach) -> Result<(), Failure> {
    let Some(own) = system.own_config() else { return Ok(()) };
    if reaches(&system.path(&own.to_string_lossy()), &system.path(path), reach) {
        return Err(Failure::new(CODE, format!("{path} is the executor's own configuration")));
    }
    Ok(())
}

/// The same rule for a Node order of another family, whose path `path` is on this host as spelled, before the executor
/// hands it to that family: `Err` with [`CODE`] when it is, or resolves into, the folder `own`, or, reaching below it, holds it.
///
/// # Errors
///
/// [`CODE`] when the order would act on `own`.
pub fn own_config_outside(own: &Path, path: &str, reach: Reach) -> Result<(), Failure> {
    if reaches(own, Path::new(path), reach) {
        return Err(Failure::new(CODE, format!("{path} is the executor's own configuration")));
    }
    Ok(())
}

/// Whether `spelled`, as spelled or resolved, is `own` or under it, or, reaching below it, holds it.
fn reaches(own: &Path, spelled: &Path, reach: Reach) -> bool {
    let below = reach == Reach::Below;
    let own_real = resolved(own);
    let real = resolved(spelled);
    let inside = |candidate: &Path| [own, own_real.as_path()].iter().any(|own| candidate.starts_with(own) || (below && own.starts_with(candidate)));
    inside(spelled) || inside(&real)
}

/// `path` with every link resolved: its nearest existing ancestor, itself included, canonicalized, and the rest appended. A
/// dangling link on the way is followed to where it points, at most 40 times, as the kernel follows links.
fn resolved(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    for _ in 0..40 {
        let mut rest = Vec::new();
        let mut at = path.as_path();
        let next = loop {
            if let Ok(real) = std::fs::canonicalize(at) {
                return rest.iter().rev().fold(real, |real, part: &&std::ffi::OsStr| real.join(part));
            }
            if let (Ok(target), Some(parent)) = (std::fs::read_link(at), at.parent()) {
                break rest.iter().rev().fold(parent.join(target), |next, part| next.join(part));
            }
            match (at.parent(), at.file_name()) {
                (Some(parent), Some(name)) => {
                    rest.push(name);
                    at = parent;
                }
                _ => return path,
            }
        };
        path = next;
    }
    path
}
