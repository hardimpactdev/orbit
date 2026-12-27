//! Keep the internet door's last policy across lost connections and agent restarts.
//! Only the agent reaches the Hub. The proxy has read-only access to the directory.
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::time::Duration;

use orbit_agent::bus::Bus;
use orbit_bus_proto::fleet::Notice;
use orbit_proto::ask;
use orbit_proto::egress::{Policy, Snapshot};

/// How long the Hub may take to answer the policy.
const ANSWER: Duration = Duration::from_secs(30);

/// Keep the policy in a root-owned directory separate from the volatile owner list.
#[cfg(target_os = "linux")]
pub(crate) fn directory(user: &str) -> PathBuf {
    Path::new("/var/lib").join(user)
}

/// Keeps the policy in `directory` as the Hub has it. While the Hub is away the last one stays.
pub(crate) async fn follow(bus: Bus, directory: impl AsRef<Path>) {
    let path = directory.as_ref().join("egress.json");
    let mut turns = bus.turns(Notice::Egress, ask::EGRESS);
    turns.first().await;
    loop {
        let taken = refresh(&bus, &path).await.map(|_| None);
        turns.after(taken).await;
    }
}

/// Asks for the policy and installs it. One at a time: an answer from before an import never replaces the one the import
/// asked for.
async fn refresh(bus: &Bus, path: &Path) -> anyhow::Result<Policy> {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    let policy = bus.ask(ask::EGRESS, &(), ANSWER).await?;
    install(path, &policy)?;
    Ok(policy)
}

/// Import is a blocking executor action. Do not start a transferred guest until
/// the Hub has reconciled incoming placement and its policy is on disk.
#[cfg(target_os = "linux")]
pub(crate) fn before_import(ctx: &crate::executor::Context, id: u64) -> Result<(), String> {
    let path = directory(&crate::executor::roles::egress::user(&ctx.roles)).join("egress.json");
    let bus = ctx.bus()?;
    let result = bus
        .block_on(refresh(bus, &path))
        .and_then(|policy| require_member(&policy, id));
    result.map_err(|error| format!("instance.host_unavailable: incoming egress policy: {error}"))
}

#[cfg(any(test, target_os = "linux"))]
fn require_member(policy: &Policy, id: u64) -> anyhow::Result<()> {
    anyhow::ensure!(policy.instances.contains_key(&id), "missing Instance {id}");
    Ok(())
}

/// Writes `policy` with the next revision, unless the file holds it already.
fn install(path: &Path, policy: &Policy) -> anyhow::Result<()> {
    let held = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<Snapshot>(&bytes).ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let count = held.as_ref().map(|held| held.revision + 1);
    // A running proxy takes only a higher revision than the one it has. Without a readable file the clock is past every
    // count.
    let clock = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(1);
    let snapshot = Snapshot::new(count.unwrap_or(clock), policy);
    let same = |held: Snapshot| {
        (held.origin, held.instances) == (snapshot.origin, snapshot.instances.clone())
    };
    if held.is_some_and(same) {
        return Ok(());
    }
    // Owner convergence grants the proxy group access to this root-owned directory.
    orbit_atomic_file::Publish::new(0o644)
        .create_parent(0o750)
        .write(path, &serde_json::to_vec(&snapshot)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_bus::{Fleet, within};

    /// The Hub's answer when Instance 7 may reach one host, or is not here.
    fn answer(here: bool) -> serde_json::Value {
        let instances = if here { json!({"7": 1}) } else { json!({}) };
        json!({"origin": null, "global": [], "projects": {"1": ["example.org"]}, "instances": instances})
    }

    fn policy(here: bool) -> Policy {
        serde_json::from_value(answer(here)).unwrap()
    }

    fn held(path: &Path) -> Snapshot {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn egress_enforce_import_requires_current_destination_membership() {
        let incoming = policy(true);
        assert!(require_member(&policy(false), 7).is_err());
        require_member(&incoming, 7).unwrap();
        assert!(require_member(&incoming, 8).is_err());
    }

    #[test]
    fn egress_enforce_counts_every_new_policy_and_only_those() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress.json");
        let restricted = policy(true);
        install(&path, &restricted).unwrap();
        let first = held(&path).revision;
        install(&path, &restricted).unwrap();
        assert_eq!(held(&path).revision, first);
        install(&path, &policy(false)).unwrap();
        assert_eq!(held(&path).revision, first + 1);
        // One that cannot be read is replaced, and still counts as newer.
        std::fs::write(&path, [0x1f, 0x8b, 0]).unwrap();
        install(&path, &restricted).unwrap();
        assert_eq!(held(&path).instances[&7].allow, ["example.org"]);
        assert!(held(&path).revision >= first);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn egress_enforce_keeps_last_policy_while_the_hub_is_away() {
        let fleet = Fleet::new("mini").await;
        fleet.on(ask::EGRESS, |_| Ok(answer(true)));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress.json");
        let following = tokio::spawn(follow(fleet.agent(), dir.path().to_owned()));
        within(|| path.exists()).await;
        let expected = held(&path);
        assert_eq!(expected.instances[&7].allow, ["example.org"]);
        fleet.stop_hub().await;
        fleet.on(ask::EGRESS, |_| Ok(answer(false)));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(held(&path), expected);
        fleet.restart_hub().await;
        within(|| held(&path).instances.is_empty()).await;
        following.abort();
    }
}
