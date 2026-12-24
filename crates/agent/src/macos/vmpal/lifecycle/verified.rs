//! Which approved provider CLI set a template refresh verified in a template's disk.
//!
//! The evidence names the disk by its VM identity, so it ends with a disk that replaces the template under the same
//! name. A file from before the approved set holds only that identity and proves no set.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::super::names::validate_template_name;

#[derive(Serialize, Deserialize)]
struct Verified {
    template_id: Uuid,
    provider_clis: String,
}

fn path(state: &Path, template: &str) -> PathBuf {
    state.join(format!("provider-template-{template}.verified"))
}

/// Records that the disk `template_id`, which `template` names now, holds the set with the digest `provider_clis`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn record(
    state: &Path,
    template: &str,
    template_id: Uuid,
    provider_clis: String,
) -> io::Result<()> {
    let evidence = serde_json::to_vec(&Verified {
        template_id,
        provider_clis,
    })?;
    orbit_atomic_file::publish_file_if_changed(&path(state, template), &evidence, 0o600)?;
    Ok(())
}

/// The digest of the set verified in `template`, while its disk is still `disk`.
pub(super) fn read(state: &Path, template: &str, disk: Uuid) -> Option<String> {
    // A user's own VM may carry any name; only a template's name is part of a path.
    validate_template_name(template).ok()?;
    let evidence = std::fs::read(path(state, template)).ok()?;
    serde_json::from_slice::<Verified>(&evidence)
        .ok()
        .filter(|verified| verified.template_id == disk)
        .map(|verified| verified.provider_clis)
}
