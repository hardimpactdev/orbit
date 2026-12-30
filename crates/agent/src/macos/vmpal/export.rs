//! `instance.task_export`: the reviewed task branch as a Git bundle, in the Hub's artifact store over the bulk lane or in
//! the node's NATS JetStream out-bucket, as the order says ([`orbit_proto::bulk::Carrier`]).
//!
//! Git builds the bundle inside the guest and `vmpal cp` brings it to a private host folder. The host then holds the bundle
//! to the Linux executor's rules before anything leaves the node: at most 16 MiB, a header that names the task branch at
//! the reviewed commit, and a guest checkout that still matches before and after. The Hub's `task_publish.rs` reads
//! the bundle unchanged. The host folder and the guest copy are removed on every path.

use std::io::{Read as _, Write as _};
use std::path::Path;
use std::sync::Arc;

use orbit_agent::Uplink;
use orbit_agent::lane::Lane;
use orbit_git::bundle_header;
use orbit_proto::ActionError;
use orbit_proto::instance_publish::{Export, MAX_BUNDLE_BYTES, UPLOAD_TIMEOUT};
use orbit_proto::object;
use serde_json::Value;

use super::git::{bundle_failed, checked, parse};
use super::guest::{GuestFile, GuestVm, SCRIPT_TIMEOUT};
use super::lifecycle::{Host, describe};
use super::scratch::Scratch;

const NOT_TRANSFERRED: &str = "Could not transfer the reviewed branch from its node.";

/// Writes the bundle of ref `$2` to the plain name `$1` in the guest's home, leaving out the base `$3` when the guest
/// holds it, and refuses a file past `$4` bytes before it is copied.
const EXPORT_SCRIPT: &str = r#"
out="$(cd ~ && pwd)/$1"
excluded=
if orbit_git cat-file -e "$3^{commit}" 2>/dev/null; then excluded="^$3"; fi
orbit_git bundle create --quiet -- "$out" "$2" $excluded
size=$(( $(/usr/bin/wc -c < "$out") ))
[ "$size" -le "$4" ]
"#;

/// Where a verified bundle goes.
pub(crate) trait BundleSink {
    /// Stores `bundle` as the object `object`.
    ///
    /// # Errors
    /// `tasks.bundle_failed` when the upload failed or timed out.
    fn upload(&self, object: &str, bundle: &[u8]) -> Result<(), ActionError>;
}

/// An order over the message bus names the bulk lane.
const NO_NATS: &str = "the order names NATS as its carrier, and the agent is not there";

fn not_transferred(detail: impl std::fmt::Display) -> ActionError {
    bundle_failed(NOT_TRANSFERRED, detail)
}

/// The node's out-bucket, written from a blocking order thread. Only NATS has one.
pub(crate) struct JetStreamSink {
    pub(crate) uplink: Uplink,
    pub(crate) runtime: tokio::runtime::Handle,
    pub(crate) prefix: String,
    pub(crate) node: String,
}

impl BundleSink for JetStreamSink {
    fn upload(&self, name: &str, bundle: &[u8]) -> Result<(), ActionError> {
        let client = self.uplink.nats().ok_or_else(|| not_transferred(NO_NATS))?;
        let js = async_nats::jetstream::new(client.clone());
        let bucket = object::out_bucket(&self.prefix, &self.node);
        let mut reader = bundle;
        self.runtime
            .block_on(async {
                tokio::time::timeout(
                    UPLOAD_TIMEOUT,
                    object::write(&js, &bucket, name, &mut reader, MAX_BUNDLE_BYTES),
                )
                .await
                .map_err(|_| "the upload timed out".to_owned())?
                .map(drop)
            })
            .map_err(not_transferred)
    }
}

/// The Hub's artifact store, written over the bulk lane from a blocking order thread.
pub(crate) struct LaneSink(pub(crate) Arc<Lane>);

impl BundleSink for LaneSink {
    /// A refused ticket keeps its own code: the bundle is fine, but this node and the Hub do not trust each other.
    fn upload(&self, name: &str, bundle: &[u8]) -> Result<(), ActionError> {
        // The verified bytes in a private file, never the copy the guest wrote.
        let mut file = tempfile::NamedTempFile::new().map_err(not_transferred)?;
        file.write_all(bundle).map_err(not_transferred)?;
        self.0
            .upload(name, file.path(), MAX_BUNDLE_BYTES, UPLOAD_TIMEOUT)
            .map(drop)
            .map_err(|error| {
                if !error.refuses_ticket() {
                    return not_transferred(error);
                }
                tracing::warn!(%error, "the ticket for a reviewed branch was refused");
                let code = error.code().map(str::to_owned);
                ActionError::from_parts(error.to_string(), code, None)
            })
    }
}

/// The bundle file's bytes, read only when it is a plain file within the cap.
///
/// # Errors
/// The file is no plain file, or holds more than [`MAX_BUNDLE_BYTES`].
fn read_capped(file: &Path) -> Result<Vec<u8>, String> {
    let meta = std::fs::symlink_metadata(file).map_err(|e| format!("bundle: {e}"))?;
    if !meta.is_file() {
        return Err("the copied bundle is no plain file".into());
    }
    if meta.len() > MAX_BUNDLE_BYTES {
        return Err(format!(
            "the bundle holds {} bytes, past the cap",
            meta.len()
        ));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(file)
        .and_then(|f| f.take(MAX_BUNDLE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("bundle: {e}"))?;
    if bytes.len() as u64 > MAX_BUNDLE_BYTES {
        return Err("the bundle grew past the cap".into());
    }
    Ok(bytes)
}

/// The receipt: the bundle's header names `reference` at exactly `commit`.
///
/// # Errors
/// The header is unreadable or names no such head.
fn verify_receipt(bytes: &[u8], reference: &str, commit: &str) -> Result<(), String> {
    let (heads, _) = bundle_header(bytes).map_err(|e| e.to_string())?;
    if heads
        .iter()
        .any(|head| head.reference == reference && head.commit == commit)
    {
        Ok(())
    } else {
        Err("the bundle does not carry the reviewed commit on the task branch".into())
    }
}

/// `instance.task_export`.
///
/// # Errors
/// `validation.failed`, `tasks.head_drift` when the guest moved, and `tasks.bundle_failed` for any other failure.
pub(crate) fn run(
    host: &dyn Host,
    owner: Option<u32>,
    sink: &dyn BundleSink,
    params: &Value,
) -> Result<Value, ActionError> {
    let Export {
        checkout,
        object,
        base,
        ..
    } = parse("instance.task_export", params)?;
    let guest = GuestVm::new(host, checkout.instance_id);
    checked(&guest, &checkout)?;

    let scratch = Scratch::new(owner).map_err(not_transferred)?;
    let file = GuestFile::new("export");
    let local = scratch.file(file.name());
    let reference = format!("refs/heads/{}", checkout.branch);
    let max = MAX_BUNDLE_BYTES.to_string();
    let built = guest
        .bash(
            EXPORT_SCRIPT,
            &[file.name(), &reference, base.as_str(), &max],
            SCRIPT_TIMEOUT,
        )
        .map_err(|e| e.to_string())
        .and_then(|output| {
            if output.success {
                Ok(())
            } else {
                Err(format!("bundle create failed: {}", describe(&output)))
            }
        })
        .and_then(|()| guest.take(&file, &local));
    // The guest's copy goes whether or not the export worked.
    guest.discard(&file);
    built.map_err(not_transferred)?;

    let bytes = read_capped(&local).map_err(not_transferred)?;
    verify_receipt(&bytes, &reference, checkout.commit.as_str()).map_err(not_transferred)?;
    checked(&guest, &checkout)?;
    sink.upload(&object.to_string(), &bytes)?;
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use serde_json::json;

    use super::super::guest::local::LocalGuest;
    use super::*;

    #[derive(Default)]
    struct Sink {
        uploads: RefCell<Vec<(String, Vec<u8>)>>,
        fails: bool,
    }

    impl BundleSink for Sink {
        fn upload(&self, object: &str, bundle: &[u8]) -> Result<(), ActionError> {
            if self.fails {
                return Err(not_transferred("the carrier is down"));
            }
            self.uploads
                .borrow_mut()
                .push((object.into(), bundle.to_vec()));
            Ok(())
        }
    }

    const OBJECT: &str = "6f1c3a52-0c1e-4f8e-9a57-2d1a0b1f7a10";

    fn order(commit: &str, base: &str) -> Value {
        json!({"instance_id": 7, "branch": "task", "commit": commit, "object": OBJECT, "base": base})
    }

    fn home_is_empty(guest: &LocalGuest) -> bool {
        std::fs::read_dir(&guest.home)
            .expect("home")
            .next()
            .is_none()
    }

    #[test]
    fn exports_the_reviewed_branch_minus_the_base_and_uploads_the_verified_bytes() {
        let guest = LocalGuest::new();
        let base = guest.repository();
        let tip = guest.commit_file("work", "done");
        let sink = Sink::default();
        assert_eq!(
            run(&guest, None, &sink, &order(&tip, &base)).expect("exported"),
            Value::Null
        );
        let uploads = sink.uploads.borrow();
        let (name, bytes) = &uploads[0];
        assert_eq!(name, OBJECT);
        let (heads, prerequisites) = bundle_header(bytes).expect("header");
        assert_eq!(heads.len(), 1);
        assert_eq!(
            (heads[0].reference.as_str(), heads[0].commit.as_str()),
            ("refs/heads/task", tip.as_str())
        );
        assert_eq!(prerequisites, [base]);
        assert!(home_is_empty(&guest), "the guest copy is removed");
    }

    #[test]
    fn a_base_the_guest_lacks_is_dropped_from_the_exclusions() {
        let guest = LocalGuest::new();
        let tip = guest.repository();
        let sink = Sink::default();
        run(&guest, None, &sink, &order(&tip, &"b".repeat(40))).expect("exported");
        let (_, prerequisites) = bundle_header(&sink.uploads.borrow()[0].1).expect("header");
        assert!(prerequisites.is_empty());
    }

    #[test]
    fn a_moved_checkout_is_head_drift_and_uploads_nothing() {
        let guest = LocalGuest::new();
        let base = guest.repository();
        let reviewed = guest.commit_file("work", "done");
        guest.commit_file("later", "unreviewed");
        let sink = Sink::default();
        let error = run(&guest, None, &sink, &order(&reviewed, &base)).expect_err("drift");
        assert_eq!(error.code(), "tasks.head_drift");
        assert!(sink.uploads.borrow().is_empty());
        assert!(!guest.runs.borrow().iter().any(|c| c.args()[0] == "cp"));
    }

    #[test]
    fn every_failure_leaves_no_guest_file_and_uploads_nothing() {
        let guest = LocalGuest::new();
        let base = guest.repository();
        let tip = guest.commit_file("work", "done");

        let sink = Sink::default();
        *guest.copy_fails.borrow_mut() = Some("out");
        let error = run(&guest, None, &sink, &order(&tip, &base)).expect_err("copy refused");
        assert_eq!(error.code(), "tasks.bundle_failed");
        assert!(home_is_empty(&guest));
        assert!(sink.uploads.borrow().is_empty());

        let sink = Sink {
            fails: true,
            ..Sink::default()
        };
        let error = run(&guest, None, &sink, &order(&tip, &base)).expect_err("upload failed");
        assert_eq!(error.code(), "tasks.bundle_failed");
        assert!(home_is_empty(&guest));

        // An empty bundle (the tip is the base) is refused by Git itself.
        let sink = Sink::default();
        let error = run(&guest, None, &sink, &order(&tip, &tip)).expect_err("empty bundle");
        assert_eq!(error.code(), "tasks.bundle_failed");
        assert!(home_is_empty(&guest));
    }

    #[test]
    fn the_guest_refuses_a_bundle_past_the_cap_before_it_is_copied() {
        let guest = LocalGuest::new();
        let base = guest.repository();
        // Incompressible content past 16 MiB.
        let big: Vec<u8> = (0u32..(17 * 1024 * 1024 / 4))
            .flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes())
            .collect();
        std::fs::write(guest.workspace.join("big"), big).expect("write");
        let tip = {
            guest.git(&["add", "-A"]);
            guest.git(&["commit", "-qm", "big"]);
            guest.git(&["rev-parse", "HEAD"])
        };
        let sink = Sink::default();
        let error = run(&guest, None, &sink, &order(&tip, &base)).expect_err("too big");
        assert_eq!(error.code(), "tasks.bundle_failed");
        assert!(!guest.runs.borrow().iter().any(|c| c.args()[0] == "cp"));
        assert!(home_is_empty(&guest));
    }

    #[test]
    fn the_host_enforces_the_cap_and_the_receipt_itself() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("b");
        std::fs::write(&file, vec![0u8; (MAX_BUNDLE_BYTES + 1) as usize]).expect("write");
        assert!(
            read_capped(&file)
                .expect_err("over")
                .contains("past the cap")
        );
        std::fs::write(&file, vec![0u8; MAX_BUNDLE_BYTES as usize]).expect("write");
        assert_eq!(
            read_capped(&file).expect("at the cap").len() as u64,
            MAX_BUNDLE_BYTES
        );

        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).expect("symlink");
        assert!(
            read_capped(&link)
                .expect_err("link")
                .contains("no plain file")
        );

        let commit = "a".repeat(40);
        let bundle = format!(
            "# v2 git bundle\n-{} x\n{commit} refs/heads/task\n\nPACK",
            "b".repeat(40)
        );
        verify_receipt(bundle.as_bytes(), "refs/heads/task", &commit).expect("matches");
        assert!(verify_receipt(bundle.as_bytes(), "refs/heads/other", &commit).is_err());
        assert!(verify_receipt(bundle.as_bytes(), "refs/heads/task", &"c".repeat(40)).is_err());
        assert!(verify_receipt(b"not a bundle", "refs/heads/task", &commit).is_err());
    }

    /// The guest moving during the export is caught after the copy: the sink is not reached.
    #[test]
    fn a_checkout_that_moves_during_the_export_is_refused() {
        struct Moving<'a>(&'a LocalGuest);
        impl Host for Moving<'_> {
            fn run(
                &self,
                command: &super::super::cli::VmpalCommand,
            ) -> Result<super::super::lifecycle::CmdOutput, String> {
                let answer = self.0.run(command);
                if command.args()[0] == "cp" {
                    self.0.commit_file("sneaky", "after the copy");
                }
                answer
            }

            fn copy_in(
                &self,
                name: &str,
                guest_path: &str,
                contents: &[u8],
            ) -> Result<super::super::lifecycle::CmdOutput, String> {
                self.0.copy_in(name, guest_path, contents)
            }
        }
        let guest = LocalGuest::new();
        let base = guest.repository();
        let tip = guest.commit_file("work", "done");
        let sink = Sink::default();
        let error = run(&Moving(&guest), None, &sink, &order(&tip, &base)).expect_err("moved");
        assert_eq!(error.code(), "tasks.head_drift");
        assert!(sink.uploads.borrow().is_empty());
    }
}
