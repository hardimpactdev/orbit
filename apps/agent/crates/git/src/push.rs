//! Fast-forward one branch on an HTTPS Git remote under an explicit lease.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    commit,
    fetch::{askpass, fetching, https, Credential},
    full_ref, invalid, parse, path, require_repository, BlobRef, Failure, NodeSystem,
    REMOTE_SECONDS,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    repository: String,
    url: String,
    #[serde(rename = "ref")]
    reference: String,
    head: String,
    expected_remote: String,
    credential: BlobRef,
    budget_ms: u64,
    start: String,
    objects_sha256: String,
}

#[derive(Debug, Serialize)]
pub struct Pushed {
    /// The branch that matched the ordered HEAD on independent remote readback.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The full object ID at the remote branch.
    pub head: String,
    /// The SHA-256 of the exact range of objects this branch sends.
    pub objects_sha256: String,
    /// Whether this invocation had to submit a push.
    pub submitted: bool,
}

const UNCONFIRMED: &str = "git.push_unconfirmed";

fn unconfirmed() -> Failure {
    Failure::new(UNCONFIRMED, "the remote ref could not be verified")
}

fn observe(
    system: &NodeSystem,
    repository: &Path,
    url: &str,
    reference: &str,
    credential: &Credential,
    settings: &[String],
) -> Result<Option<String>, Failure> {
    let output = system
        .capped(4096)
        .run(
            REMOTE_SECONDS,
            repository,
            settings,
            &credential.env,
            &["ls-remote", "--refs", "--", url, reference],
        )
        .map_err(|_| unconfirmed())?;
    if output.code != Some(0) {
        return Err(unconfirmed());
    }
    let text = std::str::from_utf8(&output.stdout).map_err(|_| unconfirmed())?;
    let text = text.trim_end_matches('\n');
    if text.is_empty() {
        return Ok(None);
    }
    let (observed_head, observed_ref) = text.split_once('\t').ok_or_else(unconfirmed)?;
    if observed_ref != reference {
        return Err(unconfirmed());
    }
    let head = commit(observed_head).map_err(|_| unconfirmed())?;
    Ok(Some(head.to_owned()))
}

/// Pushes one existing remote branch forward to the admitted commit and verifies the remote ref.
///
/// # Errors
///
/// The input or credential is invalid, the local update is not a fast-forward from the expected
/// old head, or the exact remote head cannot be confirmed.
pub fn ref_push(system: &NodeSystem, input: &Value) -> Result<Pushed, Failure> {
    let input: Input = parse(input)?;
    let repository = path(&input.repository, "repository")?;
    let url = https(&input.url)?;
    let reference = full_ref(&input.reference)?;
    if !reference.starts_with("refs/heads/") {
        return Err(invalid("ref must name a branch"));
    }
    let head = commit(&input.head)?;
    let expected = commit(&input.expected_remote)?;
    let start = commit(&input.start)?;
    crate::export::digest_field(&input.objects_sha256)?;
    let credential = askpass(
        &input.credential.bytes(system, "git.credential_missing")?,
        url,
    )?;
    let system = &system.targeted(None, Some(input.budget_ms))?;
    let mut settings = fetching("protocol.https.allow=always");
    settings.extend([
        "credential.helper=".to_owned(),
        "http.followRedirects=false".to_owned(),
    ]);
    require_repository(system, UNCONFIRMED, &repository, crate::Kind::Root)?;
    let check = [
        "--no-replace-objects",
        "merge-base",
        "--is-ancestor",
        expected,
        head,
    ];
    let fast_forward = system
        .git(crate::LOCAL_SECONDS, &repository, &check)
        .is_ok_and(|output| output.code == Some(0));
    if !fast_forward {
        return Err(Failure::new(
            "git.push_not_fast_forward",
            "the branch update is not a fast-forward",
        ));
    }
    let covered = [
        "--no-replace-objects",
        "merge-base",
        "--is-ancestor",
        start,
        expected,
    ];
    if !system
        .git(crate::LOCAL_SECONDS, &repository, &covered)
        .is_ok_and(|output| output.code == Some(0))
    {
        return Err(Failure::new(
            "git.push_object_set_mismatch",
            "the scan does not cover the expected remote range",
        ));
    }
    crate::export::checked_objects(system, &repository, head, start, &input.objects_sha256)
        .map_err(|_| {
            Failure::new(
                "git.push_object_set_mismatch",
                "the objects differ from the admitted scan",
            )
        })?;

    let remote = observe(system, &repository, url, reference, &credential, &settings)?;
    let confirmed = |submitted| Pushed {
        reference: reference.to_owned(),
        head: head.to_owned(),
        objects_sha256: input.objects_sha256.clone(),
        submitted,
    };
    if remote.as_deref() == Some(head) {
        return Ok(confirmed(false));
    }
    if remote.as_deref() != Some(expected) {
        return Err(Failure::new(
            "git.push_lease_changed",
            "the remote branch changed before push",
        ));
    }
    let lease = format!("--force-with-lease={reference}:{expected}");
    let refspec = format!("{head}:{reference}");
    // Git's exit alone cannot establish whether the remote accepted a push before communication ended.
    let _ = system.capped(4096).run(
        REMOTE_SECONDS,
        &repository,
        &settings,
        &credential.env,
        &[
            "--no-replace-objects",
            "push",
            "--porcelain",
            "--no-verify",
            "--no-follow-tags",
            &lease,
            "--",
            url,
            &refspec,
        ],
    );
    if observe(system, &repository, url, reference, &credential, &settings)?.as_deref()
        != Some(head)
    {
        return Err(unconfirmed());
    }
    Ok(confirmed(true))
}
