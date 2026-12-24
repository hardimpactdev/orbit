//! Use the portable verifier and link publisher. Only collect owned,
//! superseded releases for which Darwin can rule out open references.

use orbit_agent::{
    provider_cli::{self, Pin},
    stage,
};
use orbit_host::download::{self, Download, Transport};
use std::{
    ffi::CString,
    fs, io,
    os::unix::{
        ffi::OsStrExt as _,
        fs::{MetadataExt as _, PermissionsExt as _},
    },
    path::Path,
    time::Duration,
};

use super::{INSTALL, Outcome};

pub(super) fn download(pin: &Pin, path: &Path) -> Outcome<()> {
    download::fetch(
        &Download {
            url: &pin.artifact.url,
            transport: Transport::Https,
            timeout: Duration::from_secs(300),
            max_bytes: 512 * 1024 * 1024,
        },
        path,
    )
    .map_err(|_| INSTALL)
}

pub(super) fn executable(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.mode() & 0o777 == 0o755)
}

pub(super) fn prepare(dir: &Path) -> Outcome<()> {
    match fs::create_dir(dir) {
        Ok(()) => {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).map_err(|_| INSTALL)?
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(_) => return Err(INSTALL),
    }
    let meta = fs::symlink_metadata(dir).map_err(|_| INSTALL)?;
    if !meta.is_dir()
        || meta.uid() != crate::macos::host::effective_uid()
        || meta.mode() & 0o022 != 0
    {
        return Err(INSTALL);
    }
    Ok(())
}

pub(super) fn ready(root: &Path, pin: &Pin) -> bool {
    let name = pin.cli.folder();
    provider_cli::installed(root, pin.cli, &pin.version, &pin.artifact.sha256)
        && fs::read_link(root.join(name).join("current"))
            .is_ok_and(|v| v == Path::new(&pin.version))
        && fs::read_link(root.join("bin").join(name))
            .is_ok_and(|v| v == Path::new(&pin.cli.bin_target()))
}

pub(super) fn activate(
    root: &Path,
    pin: &Pin,
    fetch: fn(&Pin, &Path) -> Outcome<()>,
    changed: &mut bool,
) -> Outcome<()> {
    let cli = pin.cli;
    let dir = root.join(cli.folder());
    let bin = root.join("bin");
    prepare(&dir)?;
    prepare(&bin)?;
    let link = bin.join(cli.folder());
    let current = dir.join("current");
    for path in [&link, &current] {
        if fs::symlink_metadata(path).is_ok_and(|m| !m.is_symlink()) {
            return Err(INSTALL);
        }
    }
    if !provider_cli::installed(root, cli, &pin.version, &pin.artifact.sha256) {
        let scratch = tempfile::tempdir_in(root).map_err(|_| INSTALL)?;
        let archive = scratch.path().join("download");
        fetch(pin, &archive)?;
        // Inspect after the potentially long download. Never exchange an
        // existing tree while a process may still use it.
        let old = dir.join(&pin.version);
        if old.try_exists().map_err(|_| INSTALL)?
            && (!dir.join(format!(".{}.verified", pin.version)).is_file() || !unused(&old))
        {
            return Err(INSTALL);
        }
        *changed |= provider_cli::install(cli, root, &pin.version, &pin.artifact.sha256, &archive)
            .map_err(|_| INSTALL)?;
    }
    *changed |= provider_cli::switch(&current, &pin.version, cli).map_err(|_| INSTALL)?;
    *changed |= provider_cli::switch(&link, &cli.bin_target(), cli).map_err(|_| INSTALL)?;
    Ok(())
}

unsafe extern "C" {
    fn proc_listpidspath(
        kind: u32,
        info: u32,
        path: *const libc::c_char,
        flags: u32,
        buffer: *mut libc::c_void,
        size: i32,
    ) -> i32;
}

fn unused(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.is_dir() {
        return fs::read_dir(path)
            .is_ok_and(|mut entries| entries.all(|entry| entry.is_ok_and(|e| unused(&e.path()))));
    }
    if !meta.is_file() {
        return false;
    }
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut pid = 0i32;
    // SAFETY: libproc's PROC_ALL_PIDS search receives a terminated path and
    // room for one pid. Both a hit and an inspection error prohibit removal.
    unsafe {
        proc_listpidspath(
            1,
            0,
            path.as_ptr(),
            0,
            (&raw mut pid).cast(),
            size_of::<i32>() as i32,
        ) == 0
    }
}

pub(super) fn prune(root: &Path, pins: &[Pin]) {
    for pin in pins {
        let dir = root.join(pin.cli.folder());
        let Ok(current) = fs::read_link(dir.join("current")) else {
            continue;
        };
        let Ok(previous) = fs::read_link(dir.join("previous")) else {
            continue;
        };
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !stage::plain_name(&name)
                || name == pin.version
                || current == Path::new(&name)
                || previous == Path::new(&name)
            {
                continue;
            }
            let proof = dir.join(format!(".{name}.verified"));
            let Ok(stamp) = fs::read_to_string(&proof) else {
                continue;
            };
            let Some((digest, _)) = stamp.split_once(' ') else {
                continue;
            };
            if provider_cli::installed(root, pin.cli, &name, digest)
                && unused(&entry.path())
                && fs::remove_dir_all(entry.path()).is_ok()
            {
                let _ = fs::remove_file(proof);
            }
        }
    }
}
