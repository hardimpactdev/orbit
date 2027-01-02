//! The CPU and memory that each Process uses, from its cgroup, as cAdvisor reads them for the numbers over time.
//!
//! The group of a container or a service is a folder of this machine, also for one inside an Instance. Reading it wakes nobody and
//! starts nothing.

use std::{
    collections::HashMap,
    fs,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    time::Instant,
};

use super::{Guest, Look, Seen};
use crate::executor::processes::process_of;

/// The CPU time that a group had used in all, in microseconds, and when.
type Used = (u64, Instant);

/// What the last look read, by the group's inode: one that was made again is another one.
#[derive(Debug, Default)]
pub struct Usage(HashMap<u64, Used>);

impl Usage {
    /// Adds to every Process in `look` what its group below `cgroups` uses. CPU takes two looks.
    pub fn add(
        &mut self,
        cgroups: &Path,
        prefix: &str,
        guests: &[Guest],
        look: &mut Look,
        now: Instant,
    ) {
        let machine = units(&cgroups.join("system.slice"), prefix);
        let guests: HashMap<&str, _> = guests
            .iter()
            .map(|guest| {
                (
                    &*guest.life,
                    units(&guest.group.join("system.slice"), prefix),
                )
            })
            .collect();
        let mut used = HashMap::new();
        for Seen { observed, life } in look.seen.values_mut() {
            let units = match observed.instance {
                Some(_) => guests.get(&**life),
                None => Some(&machine),
            };
            let unit = units.and_then(|units| units.get(&observed.process).cloned());
            let docker = || {
                let scope = format!("system.slice/docker-{life}.scope");
                [scope, format!("docker/{life}")].map(|group| cgroups.join(group))
            };
            // The life of a container is its ID, and that of a unit has a slash.
            let group = unit.or_else(|| docker().into_iter().find(|group| group.is_dir()));
            let Some(group) = group else { continue };
            observed.memory_bytes = memory(&group);
            let Some((inode, usage)) = cpu(&group) else {
                continue;
            };
            used.insert(inode, (usage, now));
            observed.cpu_millis = self.0.get(&inode).and_then(|&(before, at)| {
                let passed = now.duration_since(at).as_millis();
                let grown = u128::from(usage.checked_sub(before)?);
                u64::try_from(grown.checked_div(passed)?).ok()
            });
        }
        self.0 = used;
    }
}

/// The groups of the services of Processes in `slice`, by the ID of each.
fn units(slice: &Path, prefix: &str) -> HashMap<u64, PathBuf> {
    let groups = fs::read_dir(slice).into_iter().flatten().flatten();
    let units = groups.filter_map(|group| {
        let name = group.file_name();
        let process = process_of(prefix, name.to_str()?.strip_suffix(".service")?)?;
        Some((process, group.path()))
    });
    units.collect()
}

/// The value of `key` in a file with one on each line.
fn field(path: &Path, key: &str) -> Option<u64> {
    let text = fs::read_to_string(path).ok()?;
    let mut lines = text.lines().filter_map(|line| line.split_once(' '));
    lines.find(|(own, _)| *own == key)?.1.trim().parse().ok()
}

fn cpu(group: &Path) -> Option<(u64, u64)> {
    let inode = fs::metadata(group).ok()?.ino();
    Some((inode, field(&group.join("cpu.stat"), "usage_usec")?))
}

/// The memory in use without the files that were not read lately, which the kernel drops first.
fn memory(group: &Path) -> Option<u64> {
    let all = fs::read_to_string(group.join("memory.current")).ok()?;
    let all: u64 = all.trim().parse().ok()?;
    let files = field(&group.join("memory.stat"), "inactive_file")?;
    Some(all.saturating_sub(files))
}
