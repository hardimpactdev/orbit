//! `instance.sync_environment`: the Instance's stored `.env` values, written into its `.env` (`env:update`, `env:sync`).
//!
//! Each key's line gets the Gateway's value through Orbit's `.env` editor ([`orbit_host::dotenv_edit`]); every other line,
//! comment and blank line stays byte for byte, so a key someone added by hand survives. A missing `.env` is made, as the
//! create makes it (`agent`, group 33, 0640). A link or any other entry that is not a regular file is refused. After a
//! change, Laravel's cached configuration goes and the Instance's running units restart, so the app reads the new value.
//!
//! With `replace` (`env:sync --force`, as in Orbit) the file holds exactly the given keys afterwards: every other line
//! goes, and the answer names the keys that went.
//!
//! `remove` names lines Orbit wrote that must go (a Route rollback withdrawing an `APP_URL` the Instance never stored),
//! each by its key and the SHA-256 of `KEY=value` as written, so no value travels for it. A line someone changed stays.

use serde::Deserialize;
use serde_json::{Value, json};

use super::attach::refresh;
use super::incus::{self, Owner, push_file};
use super::{AGENT_UID, APP_GID, Context, container_name, in_workspace, parse, project};
use orbit_host::{
    DotenvPair as Pair, DotenvReport as Report, DotenvWritten as Written, dotenv_check, dotenv_edit,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    instance_id: u64,
    /// The application folder, which holds `.env`.
    application: String,
    /// Keys to write, each value as its line holds it after `=`. Secrets.
    set: Vec<Pair>,
    /// Lines Orbit wrote that must go, by key and fingerprint.
    #[serde(default)]
    remove: Vec<Written>,
    /// Write exactly `set`, dropping every other line.
    #[serde(default)]
    replace: bool,
}

/// The file to write, with its owner, or `None` when every byte already matches; and what happened to each key.
type Edit = (Option<(Vec<u8>, Owner)>, Report);

/// The owner a new `.env` gets, as the create writes it.
fn new_owner() -> Owner {
    Owner {
        uid: AGENT_UID,
        gid: APP_GID,
        mode: "0640".into(),
    }
}

/// The key of an assignment line, `[export ]KEY=…`, as phpdotenv reads it.
fn assigned_key(line: &str) -> Option<&str> {
    let line = line.trim_start_matches('\u{feff}').trim_start();
    let rest = line
        .strip_prefix("export")
        .filter(|r| r.starts_with([' ', '\t']))
        .map_or(line, str::trim_start);
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
        .unwrap_or(rest.len());
    let (key, after) = rest.split_at(end);
    (!key.is_empty() && after.trim_start().starts_with('=')).then_some(key)
}

/// The file holding exactly `set`, in its order, with the existing owner; and the report: `written` for every key,
/// `removed` for each key of the old file that `set` does not name.
fn replaced(existing: Option<(Vec<u8>, Owner)>, set: &[Pair]) -> Edit {
    let (old, owner) = existing.unwrap_or_else(|| (Vec::new(), new_owner()));
    let text: String = set
        .iter()
        .map(|p| format!("{}={}\n", p.key, p.value))
        .collect();
    let old_text = String::from_utf8_lossy(&old);
    let mut removed: Vec<String> = old_text
        .lines()
        .filter_map(assigned_key)
        .filter(|k| !set.iter().any(|p| p.key == *k))
        .map(str::to_owned)
        .collect();
    removed.sort();
    removed.dedup();
    let report = Report {
        written: set.iter().map(|p| p.key.clone()).collect(),
        removed,
        ..Report::default()
    };
    let changed = (text.as_bytes() != old.as_slice()).then(|| (text.into_bytes(), owner));
    (changed, report)
}

/// The file after the edit, with its owner, or `None` when every byte already matches; and what happened to each key.
/// `existing` is the file as read, `None` when there is none.
fn plan(
    existing: Option<(Vec<u8>, Owner)>,
    set: &[Pair],
    remove: &[Written],
) -> Result<Edit, String> {
    let (bytes, owner, made) = match existing {
        Some((bytes, owner)) => (bytes, owner, false),
        None => (Vec::new(), new_owner(), true),
    };
    let (changed, report) = dotenv_edit(&bytes, set, remove)?;
    let changed = match changed {
        Some(mut out) => {
            if made && !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            Some(out)
        }
        None => None,
    };
    Ok((changed.map(|out| (out, owner)), report))
}

/// Params [`Params`]. Answers `{environment: {status, written, added, kept, unchanged, removed}, restarted}`: key names,
/// never a value.
pub fn sync_environment(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: Params = parse(params)?;
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    if p.set.is_empty() && p.remove.is_empty() {
        return Err("params.set names no key".into());
    }
    if p.replace && !p.remove.is_empty() {
        return Err("params.remove does not go with replace".into());
    }
    dotenv_check(&p.set, &p.remove)?;
    let s = &ctx.roles;
    let project = project(s);
    let name = container_name(p.instance_id);
    let container =
        incus::instance(&project, &name)?.ok_or_else(|| format!("container {name} not found"))?;
    if container.status != "Running" {
        return Err(format!(
            "process.target_inactive: container {name} is not running"
        ));
    }
    let file = format!("{}/.env", p.application);
    let existing = incus::pull_file(&project, &name, &file)
        .map_err(|e| format!("env.file_unsafe: {file}: {e}"))?;
    let (changed, report) = if p.replace {
        replaced(existing, &p.set)
    } else {
        plan(existing, &p.set, &p.remove)
            .map_err(|e| format!("env.configuration_invalid: {file}: {e}"))?
    };
    let mut restarted = Vec::new();
    let status = if let Some((content, owner)) = &changed {
        push_file(
            &project,
            &name,
            &file,
            owner.uid,
            owner.gid,
            &owner.mode,
            content,
        )?;
        restarted = refresh(s, &project, &name, &p.application)?;
        "changed"
    } else {
        "unchanged"
    };
    let mut environment = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    environment["status"] = json!(status);
    Ok(json!({"environment": environment, "restarted": restarted}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(key: &str, value: &str) -> Pair {
        Pair {
            key: key.into(),
            value: value.into(),
        }
    }

    fn owner() -> Owner {
        Owner {
            uid: 1000,
            gid: 1000,
            mode: "0600".into(),
        }
    }

    const FILE: &str = "# app\nAPP_NAME=Shop\nAPP_KEY=base64:old\n\nMINE=\"hand written\" # keep\r\nAPP_DEBUG=true\n";

    fn written(key: &str, line: &str) -> Written {
        use sha2::{Digest as _, Sha256};
        Written {
            key: key.into(),
            fingerprint: format!("{:x}", Sha256::digest(line.as_bytes())),
        }
    }

    #[test]
    fn remove_drops_the_line_orbit_wrote_and_keeps_a_changed_one() {
        let file = format!("{FILE}APP_URL=https://new.shop.orbit\n");
        let (out, report) = plan(
            Some((file.into_bytes(), owner())),
            &[],
            &[written("APP_URL", "APP_URL=https://new.shop.orbit")],
        )
        .unwrap();
        assert_eq!(String::from_utf8(out.unwrap().0).unwrap(), FILE);
        assert_eq!(report.removed, ["APP_URL"]);

        let edited = format!("{FILE}APP_URL=https://mine.test\n");
        let (out, report) = plan(
            Some((edited.into_bytes(), owner())),
            &[],
            &[written("APP_URL", "APP_URL=https://new.shop.orbit")],
        )
        .unwrap();
        assert!(out.is_none());
        assert_eq!(report.kept, ["APP_URL"]);

        let (out, _) = plan(None, &[], &[written("APP_URL", "APP_URL=x")]).unwrap();
        assert!(out.is_none(), "a missing file stays missing");
    }

    #[test]
    fn one_key_changes_only_its_line() {
        let (out, report) = plan(
            Some((FILE.as_bytes().to_vec(), owner())),
            &[pair("APP_KEY", "base64:new")],
            &[],
        )
        .unwrap();
        let (bytes, kept) = out.unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            FILE.replace("APP_KEY=base64:old", "APP_KEY=base64:new")
        );
        assert_eq!(
            (kept.uid, kept.gid, kept.mode.as_str()),
            (1000, 1000, "0600")
        );
        assert_eq!(report.written, ["APP_KEY"]);
        assert!(report.added.is_empty() && report.kept.is_empty());
    }

    #[test]
    fn a_new_key_is_added_at_the_end_and_every_line_stays() {
        let (out, report) = plan(
            Some((FILE.as_bytes().to_vec(), owner())),
            &[pair("NEW_KEY", "\"a b\"")],
            &[],
        )
        .unwrap();
        let text = String::from_utf8(out.unwrap().0).unwrap();
        assert_eq!(text, format!("{FILE}NEW_KEY=\"a b\"\n"));
        assert_eq!(report.added, ["NEW_KEY"]);
    }

    #[test]
    fn every_stored_key_is_written_and_a_hand_written_key_stays() {
        let (out, report) = plan(
            Some((FILE.as_bytes().to_vec(), owner())),
            &[
                pair("APP_NAME", "Shop"),
                pair("APP_KEY", "base64:new"),
                pair("APP_ENV", "development"),
            ],
            &[],
        )
        .unwrap();
        let text = String::from_utf8(out.unwrap().0).unwrap();
        assert!(text.contains("MINE=\"hand written\" # keep\r\n"));
        assert!(text.contains("APP_KEY=base64:new\n"));
        assert!(text.ends_with("APP_ENV=development\n"));
        assert_eq!(report.unchanged, ["APP_NAME"]);
        assert_eq!(report.written, ["APP_KEY"]);
        assert_eq!(report.added, ["APP_ENV"]);
    }

    #[test]
    fn a_repeat_changes_nothing() {
        let (out, report) = plan(
            Some((FILE.as_bytes().to_vec(), owner())),
            &[pair("APP_NAME", "Shop")],
            &[],
        )
        .unwrap();
        assert!(out.is_none());
        assert_eq!(report.unchanged, ["APP_NAME"]);
    }

    #[test]
    fn a_missing_file_is_made_as_the_create_makes_it() {
        let (out, report) = plan(None, &[pair("B", "2"), pair("A", "1")], &[]).unwrap();
        let (bytes, made) = out.unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "A=1\nB=2\n");
        assert_eq!(
            (made.uid, made.gid, made.mode.as_str()),
            (AGENT_UID, APP_GID, "0640")
        );
        assert_eq!(report.added, ["B", "A"]);
    }

    #[test]
    fn a_reference_stays_and_errors_name_no_value() {
        let file = b"DB_URL=${DB_HOST}/x\n".to_vec();
        let (out, report) = plan(
            Some((file, owner())),
            &[pair("DB_URL", "s3cret-value")],
            &[],
        )
        .unwrap();
        assert!(out.is_none());
        assert_eq!(report.kept, ["DB_URL"]);
        let multiline = b"KEY=\"one\ntwo\"\n".to_vec();
        let err = plan(
            Some((multiline, owner())),
            &[pair("KEY", "s3cret-value")],
            &[],
        )
        .unwrap_err();
        assert!(!err.contains("s3cret"), "{err}");
    }

    #[test]
    fn replace_writes_exactly_the_stored_keys_and_names_what_went() {
        let (out, report) = replaced(
            Some((FILE.as_bytes().to_vec(), owner())),
            &[pair("APP_KEY", "base64:new"), pair("APP_NAME", "Shop")],
        );
        let (bytes, kept) = out.unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "APP_KEY=base64:new\nAPP_NAME=Shop\n"
        );
        assert_eq!(kept.mode, "0600");
        assert_eq!(report.removed, ["APP_DEBUG", "MINE"]);
        let again = "APP_KEY=base64:new\nAPP_NAME=Shop\n".as_bytes().to_vec();
        let (out, _) = replaced(
            Some((again, owner())),
            &[pair("APP_KEY", "base64:new"), pair("APP_NAME", "Shop")],
        );
        assert!(out.is_none());
        assert_eq!(assigned_key("export  A.B = 1"), Some("A.B"));
        assert_eq!(assigned_key("# A=1"), None);
    }

    #[test]
    fn params_refuse_line_breaks_and_unknown_fields() {
        let ctx_free = |params: Value| -> Result<(), String> {
            let p: Params = parse(&params)?;
            dotenv_check(&p.set, &[])
        };
        assert!(
            ctx_free(json!({"instance_id": 1, "application": "/srv/workspace",
            "set": [{"key": "A", "value": "x\ny"}]}))
            .is_err()
        );
        assert!(
            ctx_free(json!({"instance_id": 1, "application": "/srv/workspace",
            "set": [], "other": []}))
            .is_err()
        );
    }
}
