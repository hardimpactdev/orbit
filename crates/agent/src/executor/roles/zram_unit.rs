//! The host `zram-swap.service` that `app-prod` converge installs, and the executable it runs.
//!
//! The unit runs `<agent folder>/zram-swap`, a hard link to the agent binary that last converged the unit. Agent
//! version pruning removes only version folders, and an agent rollback moves only `current`, so neither can take the
//! executable away from the unit. Converge recognises its own unit and the two shell units earlier agents wrote, by
//! content; any other unit at that path is an operator's, and converge leaves it alone.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::zram_swap::ARG;

/// The executable's name in the agent folder.
pub const HELPER: &str = "zram-swap";

/// SHA-256 of each shell unit an earlier agent wrote, with its size replaced by [`SIZE`]. Tests pin both to the
/// earlier renderings.
const LEGACY: [&str; 2] = [
    "5e951e3c6faa50876392660d172081642402315787459489bb2a0960bf68d048",
    "6f43e5d26c577122ac5413d05a5bb22355326f483406ca3a775097b017c9d775",
];

/// What stands for the size in a normalised legacy unit.
const SIZE: &str = "@SIZE@";

/// Where the legacy units wrote the size.
const LEGACY_SIZE_TARGET: &str = " > /sys/block/zram0/disksize";

/// The agent folder and the executable in it that the unit runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Helper {
    /// `/opt/<prefix>-agent`.
    pub folder: PathBuf,
    /// `/opt/<prefix>-agent/zram-swap`.
    pub path: PathBuf,
}

impl Helper {
    pub fn new(agent_folder: &str) -> Self {
        let folder = PathBuf::from(agent_folder);
        Self {
            path: folder.join(HELPER),
            folder,
        }
    }

    /// Links the running agent binary to [`Helper::path`], unless it is already that binary.
    ///
    /// `running` names the running binary (`/proc/self/exe`). It must be `<folder>/<version>/bin/orbit-agent`, a
    /// regular file owned by `owner` that only its owner may write, in a folder owned by `owner` that only its owner
    /// may write. The new link is checked to be the running binary before it replaces the old one in one rename, so a
    /// path changed meanwhile is never published. Answers whether the link changed.
    ///
    /// # Errors
    ///
    /// The running binary or the folder fails a check, or a link, rename or sync fails.
    pub fn publish(&self, running: &Path, owner: u32) -> Result<bool, String> {
        let identity = |meta: &std::fs::Metadata| (meta.dev(), meta.ino());
        let running_meta =
            std::fs::metadata(running).map_err(|e| format!("stat {}: {e}", running.display()))?;
        let source =
            std::fs::read_link(running).map_err(|e| format!("read {}: {e}", running.display()))?;
        let folder = std::fs::canonicalize(&self.folder)
            .map_err(|e| format!("resolve {}: {e}", self.folder.display()))?;
        if orbit_agent_tools::agent_install::runtime::version_of(&folder, &source).is_none() {
            return Err(format!(
                "the running agent {} is not an agent version in {}",
                source.display(),
                folder.display()
            ));
        }
        let source_meta = std::fs::symlink_metadata(&source)
            .map_err(|e| format!("stat {}: {e}", source.display()))?;
        if !source_meta.is_file() || identity(&source_meta) != identity(&running_meta) {
            return Err(format!("{} is not the running agent", source.display()));
        }
        private_to(&source, &source_meta, owner)?;
        let folder_meta = std::fs::symlink_metadata(&folder)
            .map_err(|e| format!("stat {}: {e}", folder.display()))?;
        if !folder_meta.is_dir() {
            return Err(format!("{} is not a folder", folder.display()));
        }
        private_to(&folder, &folder_meta, owner)?;
        let path = folder.join(HELPER);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && identity(&meta) == identity(&running_meta) => {
                return Ok(false);
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("stat {}: {e}", path.display())),
        }
        let staged = folder.join(format!(".{HELPER}.new"));
        remove_file(&staged)?;
        std::fs::hard_link(&source, &staged)
            .map_err(|e| format!("link {} to {}: {e}", source.display(), staged.display()))?;
        let linked = std::fs::symlink_metadata(&staged)
            .map_err(|e| format!("stat {}: {e}", staged.display()))?;
        if identity(&linked) != identity(&running_meta) {
            remove_file(&staged)?;
            return Err(format!("{} changed while linking", source.display()));
        }
        std::fs::rename(&staged, &path)
            .and_then(|()| std::fs::File::open(&folder)?.sync_all())
            .map_err(|e| format!("publish {}: {e}", path.display()))?;
        Ok(true)
    }
}

fn private_to(path: &Path, meta: &std::fs::Metadata, owner: u32) -> Result<(), String> {
    if meta.uid() != owner || meta.mode() & 0o022 != 0 {
        return Err(format!(
            "{} must be owned by uid {owner} and writable only by it",
            path.display()
        ));
    }
    Ok(())
}

fn remove_file(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("remove {}: {e}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Renders the unit: 50% RAM, priority 100, run by the agent's `zram-swap` command through `helper`.
#[must_use]
pub fn render(helper: &Path, size_bytes: u64) -> String {
    let helper = helper.display();
    format!(
        "[Unit]\n\
         Description=Configure zram swap\n\
         After=local-fs.target\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         ExecStart={helper} {ARG} start {size_bytes}\n\
         ExecStop={helper} {ARG} stop\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

/// Who wrote a unit at the unit's path, and the size it configures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// This agent's unit, byte for byte.
    Current(u64),
    /// A shell unit an earlier agent wrote, byte for byte apart from its size.
    Legacy(u64),
    /// Anything else: an operator's unit, or one edited after an agent wrote it.
    Foreign,
}

/// Recognises `content` as [`Unit::Current`] for `helper`, [`Unit::Legacy`], or [`Unit::Foreign`].
#[must_use]
pub fn classify(content: &str, helper: &Path) -> Unit {
    let start = format!("ExecStart={} {ARG} start ", helper.display());
    let current = content
        .lines()
        .find_map(|line| line.strip_prefix(start.as_str()))
        .and_then(valid_size)
        .filter(|size| render(helper, *size) == content);
    if let Some(size) = current {
        return Unit::Current(size);
    }
    match legacy_size(content) {
        Some((size, normalised)) if LEGACY.contains(&hex(&normalised).as_str()) => {
            Unit::Legacy(size)
        }
        _ => Unit::Foreign,
    }
}

/// The size a legacy unit wrote to `disksize`, and the unit with that size replaced by [`SIZE`].
fn legacy_size(content: &str) -> Option<(u64, String)> {
    if content.matches(LEGACY_SIZE_TARGET).count() != 1 {
        return None;
    }
    let (before, after) = content.split_once(LEGACY_SIZE_TARGET)?;
    let prefix = before.trim_end_matches(|c: char| c.is_ascii_digit());
    let size = valid_size(&before[prefix.len()..])?;
    prefix
        .ends_with("echo ")
        .then(|| (size, format!("{prefix}{SIZE}{LEGACY_SIZE_TARGET}{after}")))
}

fn valid_size(raw: &str) -> Option<u64> {
    raw.parse::<u64>()
        .ok()
        .filter(|size| *size >= 4096 && size % 4096 == 0 && raw == size.to_string())
}

fn hex(text: &str) -> String {
    super::check::hex(&Sha256::digest(text.as_bytes()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Both shell units earlier agents wrote, for `size_bytes`.
    pub(crate) fn legacy(size_bytes: u64) -> [String; 2] {
        [legacy_v1(size_bytes), legacy_v2(size_bytes)]
    }

    /// The unit `db4c1acf` rendered, as it wrote it.
    fn legacy_v1(size_bytes: u64) -> String {
        format!(
            "[Unit]\n\
             Description=Configure zram swap\n\
             After=local-fs.target\n\
             \n\
             [Service]\n\
             Type=oneshot\n\
             RemainAfterExit=yes\n\
             ExecStart=/bin/sh -eu -c 'modprobe zram; if [ ! -e /sys/block/zram0 ]; then cat /sys/class/zram-control/hot_add >/dev/null; fi; if [ \"$(cat /sys/block/zram0/disksize)\" = \"0\" ]; then echo lz4 > /sys/block/zram0/comp_algorithm; echo {size_bytes} > /sys/block/zram0/disksize; mkswap /dev/zram0; fi; if grep -q \"^/dev/zram0[[:space:]]\" /proc/swaps; then exit 0; fi; swapon -p 100 /dev/zram0 || {{ mkswap /dev/zram0 && swapon -p 100 /dev/zram0; }}'\n\
             ExecStop=/bin/sh -eu -c 'swapoff /dev/zram0 || true; echo 1 > /sys/block/zram0/reset || true'\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n"
        )
    }

    /// The unit `89597d98` through `c8d75c4c` rendered, as it wrote it.
    fn legacy_v2(size_bytes: u64) -> String {
        let algorithms = ["lz4", "zstd", "lzo-rle", "lzo"].join(" ");
        let script = [
            "modprobe zram".to_owned(),
            "if [ ! -e /sys/block/zram0 ]; then cat /sys/class/zram-control/hot_add >/dev/null; fi".to_owned(),
            "if grep -q \"^/dev/zram0[[:space:]]\" /proc/swaps; then exit 0; fi".to_owned(),
            format!(
                "if [ \"$(cat /sys/block/zram0/disksize)\" = \"0\" ]; then \
                 for alg in {algorithms}; do \
                 if tr -d \"[]\" < /sys/block/zram0/comp_algorithm | tr \" \" \"\\n\" | grep -qx \"$$alg\"; then \
                 echo \"$$alg\" > /sys/block/zram0/comp_algorithm; break; fi; done; \
                 echo {size_bytes} > /sys/block/zram0/disksize; mkswap /dev/zram0; \
                 elif [ \"$(blkid -p -o value -s TYPE /dev/zram0 2>/dev/null || true)\" != \"swap\" ]; then \
                 echo \"/dev/zram0 is in use and holds no swap: not formatting it\" >&2; exit 1; fi"
            ),
            "swapon -p 100 /dev/zram0".to_owned(),
        ]
        .join("; ");
        format!(
            "[Unit]\n\
             Description=Configure zram swap\n\
             After=local-fs.target\n\
             \n\
             [Service]\n\
             Type=oneshot\n\
             RemainAfterExit=yes\n\
             ExecStart=/bin/sh -eu -c '{script}'\n\
             ExecStop=/bin/sh -eu -c 'swapoff /dev/zram0 || true; echo 1 > /sys/block/zram0/reset || true'\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n"
        )
    }

    #[test]
    fn legacy_fingerprints_are_the_earlier_units() {
        for (unit, fingerprint) in legacy(4096).iter().zip(LEGACY) {
            assert_eq!(hex(&legacy_size(unit).unwrap().1), fingerprint);
        }
    }

    #[test]
    fn units_are_recognised_by_their_exact_content() {
        let helper = Path::new("/opt/orbit-agent/zram-swap");
        let current = render(helper, 1_028_358_144);
        assert_eq!(classify(&current, helper), Unit::Current(1_028_358_144));
        let exec: Vec<&str> = current
            .lines()
            .filter(|line| line.starts_with("Exec"))
            .collect();
        assert_eq!(
            exec,
            [
                "ExecStart=/opt/orbit-agent/zram-swap zram-swap start 1028358144",
                "ExecStop=/opt/orbit-agent/zram-swap zram-swap stop",
            ]
        );
        // Another helper path, an edit or a size that is not whole pages is not this agent's unit.
        assert_eq!(
            classify(&current, Path::new("/opt/x/zram-swap")),
            Unit::Foreign
        );
        assert_eq!(classify(&format!("{current}\n"), helper), Unit::Foreign);
        assert_eq!(classify(&render(helper, 4097), helper), Unit::Foreign);
        for size in [4096, 1_028_358_144, 68_719_476_736] {
            for unit in legacy(size) {
                assert_eq!(classify(&unit, helper), Unit::Legacy(size));
                assert_eq!(
                    classify(&unit.replace("lz4", "zstd"), helper),
                    Unit::Foreign
                );
                assert_eq!(classify(&unit.replace("\n", "\r\n"), helper), Unit::Foreign);
                assert_eq!(classify(&format!("#\n{unit}"), helper), Unit::Foreign);
                let padded = unit.replace(&format!("echo {size} "), &format!("echo 0{size} "));
                assert_eq!(classify(&padded, helper), Unit::Foreign);
            }
        }
        assert_eq!(classify("", helper), Unit::Foreign);
    }
}
