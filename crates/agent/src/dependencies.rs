//! Shared workspace scan used by the agent's typed dependency RPC.

use orbit_proto::dependencies::{Inventory, Lockfile};

/// Reads and parses the supported files at the checkout root. The reader distinguishes absent
/// files from failed reads and bounds the amount it reads from each file.
pub fn scan(
    mut read: impl FnMut(Lockfile) -> Result<Option<Vec<u8>>, String>,
) -> Result<Inventory, String> {
    let mut files = Vec::new();
    for file in Lockfile::ALL {
        if let Some(preferred) = file.preferred()
            && files.iter().any(|(present, _)| *present == preferred)
        {
            continue;
        }
        if let Some(bytes) = read(file)? {
            let packages = file
                .parse(&bytes)
                .map_err(|error| format!("dependencies.lockfile_invalid: {error}"))?;
            files.push((file, packages));
        }
    }
    let inventory = Inventory::from_lockfiles(files);
    if !inventory.fits_reply() {
        return Err(
            "dependencies.inventory_too_large: the workspace inventory exceeds the reply limit"
                .into(),
        );
    }
    Ok(inventory)
}
