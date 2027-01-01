//! Shared workspace scan used by the agent's typed dependency RPC.

use orbit_proto::dependencies::{Head, Inventory, Lockfile};

/// Where the checkout is whose Git folder `read` reads files of. `None` when that does not tell, as in a linked worktree.
pub fn head(read: impl Fn(&str) -> Option<Vec<u8>>) -> Option<Head> {
    let text = |path: &str| String::from_utf8(read(path)?).ok();
    let commit = |text: &str| {
        let text = text.trim_end();
        let hex = |byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        (matches!(text.len(), 40 | 64) && text.bytes().all(hex)).then(|| text.to_owned())
    };
    let head = text("HEAD")?;
    let Some(name) = head.trim_end().strip_prefix("ref: ") else {
        return Some(Head {
            commit: commit(&head)?,
            branch: None,
        });
    };
    let branch = name.strip_prefix("refs/heads/")?;
    if branch
        .split('/')
        .any(|part| matches!(part, "" | "." | ".."))
    {
        return None;
    }
    let loose = text(name).and_then(|text| commit(&text));
    let packed = || {
        let packed = text("packed-refs")?;
        let mut lines = packed.lines().filter_map(|line| line.split_once(' '));
        commit(lines.find(|(_, of)| *of == name)?.0)
    };
    Some(Head {
        commit: loose.or_else(packed)?,
        branch: Some(branch.to_owned()),
    })
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checkout_tells_its_branch_and_commit() {
        let (old, new) = ("1".repeat(40), "a".repeat(40));
        let packed = format!(
            "# pack-refs with: peeled\n{old} refs/heads/main\n{old} refs/heads/feature/x\n^{new}\n"
        );
        let at = |files: &[(&str, String)]| {
            head(|path| {
                let file = files.iter().find(|(name, _)| *name == path)?;
                Some(file.1.clone().into_bytes())
            })
            .map(|head| (head.commit, head.branch))
        };
        let on = |branch: &str| ("HEAD", format!("ref: refs/heads/{branch}\n"));
        let packed = ("packed-refs", packed);
        // A loose ref is newer than a packed one.
        assert_eq!(
            at(&[
                on("main"),
                ("refs/heads/main", format!("{new}\n")),
                packed.clone()
            ]),
            Some((new.clone(), Some("main".into())))
        );
        assert_eq!(
            at(&[on("feature/x"), packed.clone()]),
            Some((old, Some("feature/x".into())))
        );
        assert_eq!(
            at(&[("HEAD", format!("{new}\n"))]),
            Some((new.clone(), None))
        );
        for unknown in [
            vec![],
            vec![on("gone"), packed.clone()],
            vec![on("../../secret"), ("refs/heads/../../secret", new.clone())],
            vec![("HEAD", "ref: refs/remotes/origin/main".into())],
            vec![("HEAD", "elsewhere".into())],
        ] {
            assert_eq!(at(&unknown), None, "{unknown:?}");
        }
    }
}
