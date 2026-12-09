use std::fs::{self, File, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use tempfile::{Builder, TempDir};

use crate::Error;

pub(super) fn default_base() -> Option<&'static Path> {
    #[cfg(target_os = "linux")]
    return Some(Path::new("/dev/shm"));
    #[cfg(not(target_os = "linux"))]
    None
}

pub(super) fn create(base: &Path) -> Result<TempDir, Error> {
    let base = base
        .canonicalize()
        .map_err(|error| Error::Directory(error.kind()))?;
    let directory = private_dir(&base)?;
    let file = File::open(directory.path()).map_err(|error| Error::Directory(error.kind()))?;
    if !is_ram_backed(&file)? {
        return Err(Error::NonRamDirectory);
    }
    Ok(directory)
}

pub(super) fn private_dir(base: &Path) -> Result<TempDir, Error> {
    let permissions = Permissions::from_mode(0o700);
    let directory = Builder::new()
        .prefix("orbit-bw-")
        .permissions(permissions.clone())
        .tempdir_in(base)
        .map_err(|error| Error::Directory(error.kind()))?;
    // The creation mode prevents broader access even before adjusting for umask.
    fs::set_permissions(directory.path(), permissions)
        .map_err(|error| Error::Directory(error.kind()))?;
    Ok(directory)
}

#[cfg(target_os = "linux")]
fn is_ram_backed(directory: &File) -> Result<bool, Error> {
    let mount = rustix::fs::fstatfs(directory)
        .map_err(|error| Error::Directory(io::Error::from(error).kind()))?;
    // TMPFS_MAGIC from linux/magic.h.
    Ok(mount.f_type == 0x0102_1994)
}

#[cfg(target_os = "macos")]
fn is_ram_backed(directory: &File) -> Result<bool, Error> {
    use std::ffi::CStr;
    use std::time::Duration;

    use serde::Deserialize;
    use subprocess::{Exec, Redirection};

    #[derive(Deserialize)]
    struct Images {
        images: Vec<Image>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    struct Image {
        #[serde(rename = "image-path")]
        path: Option<String>,
        shadow_path: Option<String>,
        system_entities: Vec<Device>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    struct Device {
        dev_entry: Option<String>,
    }

    let mount = rustix::fs::fstatfs(directory)
        .map_err(|error| Error::Directory(io::Error::from(error).kind()))?;
    let fs_type = mount.f_fstypename.map(|byte| byte.to_ne_bytes()[0]);
    if CStr::from_bytes_until_nul(&fs_type).is_ok_and(|name| name.to_bytes() == b"tmpfs") {
        return Ok(true);
    }
    let source = mount.f_mntfromname.map(|byte| byte.to_ne_bytes()[0]);
    let Ok(device) = CStr::from_bytes_until_nul(&source) else {
        return Ok(false);
    };
    if !device.to_bytes().starts_with(b"/dev/disk") {
        return Ok(false);
    }

    // The filesystem type on a macOS RAM disk is usually HFS or APFS.
    // Check that the exact mounted device comes from a shadow-free ram:// image.
    let command = Exec::cmd("/usr/bin/hdiutil")
        .args(["info", "-plist"])
        .env_clear()
        .stdin(Redirection::Null);
    let output = crate::process::run(command, Duration::from_secs(5), 1024 * 1024)
        .map_err(|_| Error::RamInspection)?;
    let images: Images = plist::from_bytes(&output).map_err(|_| Error::RamInspection)?;
    Ok(images.images.iter().any(|image| {
        image.shadow_path.is_none()
            && image.path.as_deref().is_some_and(|path| {
                path.strip_prefix("ram://").is_some_and(|size| {
                    !size.is_empty() && size.bytes().all(|byte| byte.is_ascii_digit())
                })
            })
            && image.system_entities.iter().any(|entity| {
                entity.dev_entry.as_deref().map(str::as_bytes) == Some(device.to_bytes())
            })
    }))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn is_ram_backed(_directory: &File) -> Result<bool, Error> {
    Ok(false)
}
