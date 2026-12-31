//! The host exports only committed Git objects. The guest sees no credential.

use std::path::Path;

use orbit_agent::lane::Lane;
use orbit_git::{
    At, BundleInput, Failure, FetchInput, NodeSystem, bundle_ensure, verify_checkout,
    worktree_clean,
};
use orbit_proto::{
    ActionError,
    bulk::Carrier,
    instance_publish::{
        CHECKOUT_DIRTY, CleanCheckout, Export, FetchMergeBase, HEAD_DRIFT, MAX_BUNDLE_BYTES,
        TaskCheckout, UPLOAD_TIMEOUT, VerifyCheckout,
    },
    object,
};
use serde_json::Value;

use super::{AGENT_UID, Context, WORKSPACE, container_name, git_at, incus, parse, project_of};
use crate::executor::cancellation;

fn drift() -> ActionError {
    ActionError::coded(
        HEAD_DRIFT,
        "The task checkout no longer matches the reviewed branch and commit.",
    )
}

fn git_failure(error: Failure) -> ActionError {
    if matches!(
        error.code,
        "git.bundle_head_mismatch" | "git.ref_missing" | "git.ref_symbolic"
    ) {
        return drift();
    }
    ActionError::coded(
        "tasks.bundle_failed",
        "Could not read the task checkout for publication.",
    )
}

fn checked(system: &NodeSystem, at: &At, checkout: &TaskCheckout) -> Result<(), ActionError> {
    checked_in(system, WORKSPACE, Some(at), checkout)
}

fn checked_in(
    system: &NodeSystem,
    tree: &str,
    at: Option<&At>,
    checkout: &TaskCheckout,
) -> Result<(), ActionError> {
    cancellation::checkpoint()?;
    if verify_checkout(system, tree, at, &checkout.branch, checkout.commit.as_str())
        .map_err(git_failure)?
    {
        Ok(())
    } else {
        Err(drift())
    }
}

pub(in crate::executor) fn verify(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let order: VerifyCheckout = parse(params)?;
    let id = order.checkout.instance_id;
    let at = git_at(&project_of(&ctx.roles, id)?, &container_name(id))?;
    verify_in(&NodeSystem::new(), WORKSPACE, Some(&at), &order)
}

fn verify_in(
    system: &NodeSystem,
    tree: &str,
    at: Option<&At>,
    order: &VerifyCheckout,
) -> Result<Value, ActionError> {
    checked_in(system, tree, at, &order.checkout)?;
    if !order.clean {
        return Ok(Value::Null);
    }
    if !worktree_clean(system, tree, at).map_err(git_failure)? {
        return Err(ActionError::coded(
            CHECKOUT_DIRTY,
            "The checkout has changes that are not committed. Commit or remove them.",
        ));
    }
    Ok(serde_json::json!(CleanCheckout { clean: true }))
}

pub(in crate::executor) fn export(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let Export {
        checkout,
        object,
        base,
        carrier,
    } = parse(params)?;
    let sender = Sender::of(ctx, carrier).ok_or_else(failed)?;
    let system = NodeSystem::new();
    let at = git_at(
        &project_of(&ctx.roles, checkout.instance_id)?,
        &container_name(checkout.instance_id),
    )?;
    checked(&system, &at, &checkout)?;
    let directory = tempfile::tempdir().map_err(|_| failed())?;
    let bundle = directory.path().join("reviewed.bundle");
    let path = bundle.to_str().ok_or_else(failed)?;
    let input = BundleInput::from_guest(
        WORKSPACE,
        &checkout.branch,
        path,
        at.clone(),
        checkout.commit.as_str(),
    )
    .and_then(|input| input.excluding(vec![base.as_str().to_owned()]))
    .map_err(git_failure)?;
    bundle_ensure(&system, &input).map_err(git_failure)?;
    checked(&system, &at, &checkout)?;
    sender.send(&object.to_string(), &bundle)?;
    Ok(Value::Null)
}

fn failed() -> ActionError {
    ActionError::coded(
        "tasks.bundle_failed",
        "Could not transfer the reviewed branch from its node.",
    )
}

/// What takes a bundle from this node to the Hub.
enum Sender<'c> {
    /// This node's out-bucket.
    Nats {
        link: &'c crate::executor::Link,
        bucket: String,
    },
    /// The upload the Hub's artifact store expects.
    Bulk(&'c Lane),
}

impl<'c> Sender<'c> {
    /// None when this agent has no such carrier.
    fn of(ctx: &'c Context, carrier: Carrier) -> Option<Self> {
        Some(match carrier {
            Carrier::Nats => Self::Nats {
                link: ctx.link.as_ref()?,
                bucket: object::out_bucket(&ctx.subject_prefix, &ctx.node),
            },
            Carrier::Bulk => Self::Bulk(ctx.lane.as_ref()?),
        })
    }

    /// A refused ticket keeps its own code: the bundle is fine, but this node and the Hub do not trust each other.
    fn send(&self, name: &str, bundle: &Path) -> Result<(), ActionError> {
        let generic = |error: String| {
            tracing::warn!(%error, "send a reviewed branch to the Hub");
            failed()
        };
        match self {
            Self::Nats { link, bucket } => link
                .runtime
                .block_on(Self::put(link, bucket, name, bundle))
                .map_err(generic),
            Self::Bulk(lane) => lane
                .upload(name, bundle, MAX_BUNDLE_BYTES, UPLOAD_TIMEOUT)
                .map(drop)
                .map_err(|error| {
                    if error.refuses_ticket() {
                        tracing::warn!(%error, "the ticket for a reviewed branch was refused");
                        crate::executor::bulk::error(&error)
                    } else {
                        generic(error.to_string())
                    }
                }),
        }
    }

    async fn put(
        link: &crate::executor::Link,
        bucket: &str,
        name: &str,
        bundle: &Path,
    ) -> Result<(), String> {
        let mut reader = tokio::fs::File::open(bundle)
            .await
            .map_err(|e| format!("open the bundle: {e}"))?;
        let js = async_nats::jetstream::new(link.nats()?.clone());
        tokio::time::timeout(
            UPLOAD_TIMEOUT,
            object::write(&js, bucket, name, &mut reader, MAX_BUNDLE_BYTES),
        )
        .await
        .map_err(|_| "the upload exceeded its deadline")?
        .map(drop)
    }
}

pub(in crate::executor) fn sync_head(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    use orbit_agent::task_sync::{self, unavailable};
    use orbit_incus::{Local, LocalCommand};
    use std::time::{Duration, Instant};

    let order = task_sync::order(params)?;
    let checkout = &order.checkout;
    let project = project_of(&ctx.roles, checkout.instance_id)?;
    let name = container_name(checkout.instance_id);
    let mirror = super::mirror(&ctx.roles, checkout.instance_id);
    let head = super::fetch(
        &mirror,
        &order.repository_url,
        &checkout.branch,
        true,
        Some(&order.source_token),
    )
    .map_err(|_| unavailable())?;
    if head.as_deref() != Some(order.published.as_str()) {
        return Err(task_sync::drift());
    }
    let dir = tempfile::tempdir().map_err(|_| unavailable())?;
    let path = dir.path().join("task.bundle");
    let path = path.to_str().ok_or_else(unavailable)?;
    let reference = format!("refs/heads/{}", checkout.branch);
    let bundle = BundleInput::new(&mirror, &reference, path)
        .and_then(|input| input.excluding(vec![order.starting_commit.as_str().to_owned()]))
        .map_err(|_| unavailable())?;
    bundle_ensure(&NodeSystem::new(), &bundle).map_err(|_| unavailable())?;
    cancellation::checkpoint()?;
    let guest = format!("/tmp/orbit-sync-{}.bundle", uuid::Uuid::new_v4());
    if incus::push_node_file(
        &project,
        &name,
        path,
        &guest,
        (AGENT_UID, AGENT_UID, "0600"),
    )
    .is_err()
    {
        let _ = incus::remove_file(&project, &name, &guest);
        return Err(unavailable());
    }
    let argv = task_sync::linux_argv(&order, &guest);
    let command = LocalCommand {
        argv: &argv,
        uid: AGENT_UID,
        gid: AGENT_UID,
        cwd: WORKSPACE,
        stdin: None,
        max_output: 16384,
    };
    let answer = Local::default().exec(
        &project,
        &name,
        &command,
        Instant::now() + Duration::from_secs(60),
    );
    incus::remove_file(&project, &name, &guest).map_err(|_| unavailable())?;
    task_sync::result(answer.map_err(|_| unavailable())?.code)
}

pub(in crate::executor) fn fetch_merge_base(
    ctx: &Context,
    params: &Value,
) -> Result<Value, ActionError> {
    let order: FetchMergeBase = parse(params)?;
    let failed = || {
        ActionError::coded(
            "tasks.merge_base_unavailable",
            "Could not bring the pinned default-branch commit into the task checkout.",
        )
    };
    if !super::valid_branch(&order.base_branch) || order.base_branch == order.checkout.branch {
        return Err(failed());
    }
    let project = project_of(&ctx.roles, order.checkout.instance_id)?;
    let name = container_name(order.checkout.instance_id);
    let at = git_at(&project, &name)?;
    let system = NodeSystem::new();
    checked(&system, &at, &order.checkout)?;
    let mirror = super::mirror(&ctx.roles, order.checkout.instance_id);
    let head = super::fetch(
        &mirror,
        &order.repository_url,
        &order.base_branch,
        true,
        Some(&order.source_token),
    )
    .map_err(|_| failed())?;
    if head.as_deref() != Some(order.base.as_str()) {
        return Err(ActionError::coded(
            "tasks.merge_base_changed",
            "The default branch advanced before the merge round could start.",
        ));
    }

    let dir = tempfile::tempdir().map_err(|_| failed())?;
    let path = dir.path().join("base.bundle");
    let path = path.to_str().ok_or_else(failed)?;
    let reference = format!("refs/heads/{}", order.base_branch);
    let bundle = BundleInput::new(&mirror, &reference, path)
        .and_then(|input| input.excluding(vec![order.starting_commit.as_str().to_owned()]))
        .map_err(|_| failed())?;
    bundle_ensure(&system, &bundle).map_err(|_| failed())?;
    cancellation::checkpoint()?;
    let guest = format!("/tmp/orbit-merge-{}.bundle", uuid::Uuid::new_v4());
    if incus::push_node_file(
        &project,
        &name,
        path,
        &guest,
        (AGENT_UID, AGENT_UID, "0600"),
    )
    .is_err()
    {
        let _ = incus::remove_file(&project, &name, &guest);
        return Err(failed());
    }
    let tracking = format!("refs/remotes/origin/{}", order.base_branch);
    let fetched = FetchInput::bundle(WORKSPACE, &guest, &reference, &tracking, Some(at.clone()))
        .and_then(|input| orbit_git::fetch(&system, &input));
    incus::remove_file(&project, &name, &guest).map_err(|_| failed())?;
    if fetched.map_err(|_| failed())?.commit.as_deref() != Some(order.base.as_str()) {
        return Err(failed());
    }
    checked(&system, &at, &order.checkout)?;
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use orbit_agent::lane::HubKey;
    use orbit_bulk::code;
    use orbit_bulk::identity::Principal;
    use orbit_bulk::ticket::{Kind, Mode, Ticket};
    use orbit_proto::bulk::{Reply, SignedTicket};

    use super::*;

    /// The commit alone satisfies a task publication. The run of a workflow also needs that nothing else changed, staged,
    /// unstaged or untracked, and is told so in words an older agent would not use.
    #[test]
    fn only_a_workflow_needs_a_clean_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("/usr/bin/git")
                .current_dir(dir.path())
                .env_clear()
                .envs([
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                    ("GIT_CONFIG_NOSYSTEM", "1"),
                ])
                .args([
                    "-c",
                    "user.name=Orbit",
                    "-c",
                    "user.email=orbit@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let lock = dir.path().join("composer.lock");
        std::fs::write(&lock, "one").unwrap();
        std::fs::write(dir.path().join(".gitignore"), "vendor\n").unwrap();
        git(&["init", "-qb", "sched-1"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "upgrade"]);
        std::fs::write(dir.path().join("vendor"), "ignored").unwrap();
        let head = git(&["rev-parse", "HEAD"]);
        let tree = dir.path().to_str().unwrap();
        let verify = |clean: bool| {
            let mut params =
                serde_json::json!({"instance_id": 1, "branch": "sched-1", "commit": head});
            if clean {
                params["clean"] = true.into();
            }
            let order = serde_json::from_value(params).unwrap();
            verify_in(&NodeSystem::new(), tree, None, &order)
        };
        let dirty = |what: &str| {
            assert_eq!(verify(true).unwrap_err().code(), CHECKOUT_DIRTY, "{what}");
            assert_eq!(verify(false).unwrap(), Value::Null, "{what}");
        };
        let clean = || assert_eq!(verify(true).unwrap(), serde_json::json!({"clean": true}));
        clean();

        std::fs::write(&lock, "regenerated").unwrap();
        dirty("unstaged");
        git(&["add", "."]);
        dirty("staged");
        git(&["reset", "-q", "--hard"]);
        std::fs::write(dir.path().join("new"), "new").unwrap();
        dirty("untracked");
        std::fs::remove_file(dir.path().join("new")).unwrap();
        clean();

        git(&["commit", "-q", "--allow-empty", "-m", "later"]);
        for clean in [true, false] {
            assert_eq!(verify(clean).unwrap_err().code(), HEAD_DRIFT);
        }
    }

    /// A ticket the Hub did not sign reaches the caller as that. An upload the Hub does not expect stays a failed bundle.
    #[test]
    fn a_refused_upload_ticket_keeps_its_code() {
        let key = |seed| ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        let now = orbit_bulk::now();
        let forged = Ticket {
            v: Ticket::version(),
            ticket_id: "t".into(),
            artifact_id: "bundle-1".into(),
            kind: Kind::TaskBundle,
            mode: Mode::HubUpload,
            write_once: false,
            source: Principal::Node("a".into()),
            dest: Principal::Hub,
            sha256: None,
            max_bytes: 9,
            issued_at: now,
            expires_at: now + 60,
            peer_endpoints: Vec::new(),
        }
        .sign(&key(5));
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("reviewed.bundle");
        std::fs::write(&bundle, b"bundle").unwrap();
        for (reply, expected) in [
            (
                Reply::Ticket {
                    ticket: SignedTicket(forged.clone()),
                },
                code::TICKET_INVALID,
            ),
            (
                Reply::Refused {
                    code: code::MISSING.into(),
                    message: "the Hub expects no such upload".into(),
                },
                "tasks.bundle_failed",
            ),
        ] {
            let ask: orbit_agent::lane::Ask =
                Box::new(move |_| Box::pin(std::future::ready(Ok(reply.clone()))));
            let pinned = HubKey::new(Some(key(4).verifying_key().to_bytes()));
            let lane = Lane::new("a", ask, pinned, dir.path());
            let error = Sender::Bulk(&lane).send("bundle-1", &bundle).unwrap_err();
            assert_eq!(error.code(), expected);
            assert!(!error.message().contains(&forged), "{error}");
        }
    }
}
