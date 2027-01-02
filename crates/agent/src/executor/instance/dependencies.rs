use std::{
    io::{self, Write},
    time::{Duration, Instant},
};

use orbit_incus::{FilePath, Local};
use orbit_proto::{
    dependencies::{Inventory, MAX_LOCKFILE_BYTES},
    rpc::DependencyScan,
};

use super::{Context, WORKSPACE, container_name, git_at, mirror, project_of, release};

pub(in crate::executor) fn scan(ctx: &Context, call: DependencyScan) -> Result<Inventory, String> {
    let (project, name) = if call.production {
        release::live_name(ctx, call.instance_id)
            .map_err(|error| error.to_string())?
            .ok_or("instance.workspace_unavailable: the Instance has no live release")?
    } else {
        (
            project_of(&ctx.roles, call.instance_id)?,
            container_name(call.instance_id),
        )
    };
    let client = Local::default();
    let deadline = Instant::now() + Duration::from_secs(8);
    let root = FilePath::new(&project, &name, WORKSPACE).map_err(|error| error.to_string())?;
    if client
        .stat_file(root, deadline)
        .map_err(|_| "instance.workspace_unavailable: the Instance workspace could not be read")?
        .is_none_or(|info| info.kind != orbit_incus::FileKind::Directory)
    {
        return Err("instance.workspace_unavailable: the Instance workspace is missing".into());
    }
    // A file that is too large or unreadable is there all the same.
    let text = |path: &str| {
        let path = format!("{WORKSPACE}/{path}");
        let path = FilePath::new(&project, &name, &path).map_err(std::io::Error::other)?;
        let mut bytes = LockfileBuffer::default();
        let found = client.get_file(path, &mut bytes, deadline);
        match found.map_err(std::io::Error::other)? {
            Some(_) => Ok(bytes.bytes),
            None => Err(std::io::ErrorKind::NotFound.into()),
        }
    };
    if let Some(branch) = &call.branch {
        let head = orbit_agent::dependencies::head(|path| text(&format!(".git/{path}")).ok())
            .ok_or("dependencies.checkout_unusable: the checkout does not tell its commit")?;
        // The node's own mirror has every commit that came through Orbit, also while the Instance sleeps. The guest has the rest.
        let mirror = mirror(&ctx.roles, call.instance_id);
        let guest = git_at(&project, &name)?;
        let repositories = [(mirror.as_str(), None), (WORKSPACE, Some(&guest))];
        return orbit_agent::dependencies::committed(&repositories, head, branch, deadline);
    }
    let lockfiles = || {
        orbit_agent::dependencies::scan(|file| {
            let path = format!("{WORKSPACE}/{}", file.name());
            let path = FilePath::new(&project, &name, &path).map_err(|error| error.to_string())?;
            let mut bytes = LockfileBuffer::default();
            let result = client.get_file(path, &mut bytes, deadline);
            if bytes.oversized {
                return Err(format!(
                    "dependencies.lockfile_invalid: {} exceeds the lockfile size limit",
                    file.name()
                ));
            }
            result.map(|found| found.map(|_| bytes.bytes)).map_err(|_| {
                format!(
                    "dependencies.lockfile_unreadable: could not read {}",
                    file.name()
                )
            })
        })
    };
    let release = call.production.then(|| name.clone());
    orbit_agent::dependencies::observe(release, text, lockfiles)
}

#[derive(Default)]
struct LockfileBuffer {
    bytes: Vec<u8>,
    oversized: bool,
}

impl Write for LockfileBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_LOCKFILE_BYTES - self.bytes.len() {
            self.oversized = true;
            return Err(io::Error::other("lockfile exceeds the size limit"));
        }
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
