//! Where development mail goes: the switch of an `app-dev` node to the fleet's Mailpit, and the target one Instance gets.
//!
//! The Gateway sends the active `mail-dev` holder's SMTP listener. Until it sends one that answers, nothing changes: the
//! node keeps its own Mailpit, if it still has one, and every proxy keeps its target. Then, in this order, so mail never
//! has nowhere to go: the guard ACL opens the new target beside the old one, each container's proxies move to it, the
//! node's own Mailpit goes, and the guard ACL keeps only the new target. A container that could not move holds the last
//! two steps back; the node reports itself switched only at the end, so the next converge continues.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use orbit_proto::{ActionError, MailTarget};
use serde_json::{Value, json};

use super::{
    Context, FLAVOR, Settings, dev_container_names, dev_projects, incus, instances, mail,
    mail_proxy, nested_project, rebind, reconcile_dev_containers_with,
};
use crate::executor::roles::{self, access, mailpit};

/// Serializes the changes of the stored target.
static TARGET: Mutex<()> = Mutex::new(());

/// The container work of one pass: the containers it changed, and what kept others from moving.
#[derive(Debug, Default, PartialEq)]
struct Pass {
    changed: Vec<String>,
    problems: Vec<String>,
}

/// The node's side of the switch.
trait Node {
    fn answers(&mut self, target: MailTarget) -> bool;
    /// Has the guard ACL admit what [`mailpit::Files::open`] names now.
    fn open(&mut self) -> Result<(), String>;
    fn retarget(&mut self, target: MailTarget) -> Result<Pass, String>;
    /// Removes the node's own Mailpit. Answers whether there was anything to remove.
    fn remove_own(&mut self) -> Result<bool, String>;
}

struct Live<'a> {
    ctx: &'a Context,
    s: &'a Settings,
}

impl Node for Live<'_> {
    fn answers(&mut self, target: MailTarget) -> bool {
        mailpit::answers(target, Duration::from_secs(10))
    }

    fn open(&mut self) -> Result<(), String> {
        open(self.s)
    }

    fn retarget(&mut self, target: MailTarget) -> Result<Pass, String> {
        let mut pass = Pass::default();
        for project in dev_projects(self.s) {
            let names = dev_container_names(&project)?;
            let nested = instances::hosts_nested(self.s) && project == nested_project(self.s);
            let mut maintenance = instances::Maintenance::development();
            reconcile_dev_containers_with(
                &mut maintenance,
                &project,
                &names,
                nested,
                |name| Ok(incus::instance(&project, name)?.map(|instance| instance.status)),
                |id, name, state| {
                    let moved = if state == "Running" {
                        retarget_running(&self.ctx.roles, &project, name, id, target)
                    } else {
                        // It boots with the target; a frozen container takes it when it wakes.
                        rebind::mail_services(&self.s.prefix, &project, name, target, false)
                    };
                    match moved {
                        Ok(true) => pass.changed.push(format!("{project}/{name}")),
                        Ok(false) => {}
                        Err(error) => pass.problems.push(format!("{project}/{name}: {error}")),
                    }
                    Ok(())
                },
                "Instance development mail could not be reconciled",
            );
            pass.problems.extend(maintenance.busy.into_values());
            pass.problems.extend(
                maintenance
                    .skipped
                    .into_iter()
                    .map(|name| format!("{project}/{name}: instance state could not be read")),
            );
        }
        Ok(pass)
    }

    fn remove_own(&mut self) -> Result<bool, String> {
        let report = roles::run(&mailpit::uninstall(self.s))?;
        Ok(report.iter().any(|step| step["changed"] == true))
    }
}

fn open(s: &Settings) -> Result<(), String> {
    if let Some(gateway) = access::bridge_gateway(s)? {
        access::guard_converge(s, FLAVOR, gateway)?;
    }
    Ok(())
}

/// Moves a running container's proxies to `target` and has both greet from there. A container whose ports or units are
/// not Orbit's keeps them: its mail never went through Orbit.
fn retarget_running(
    s: &Settings,
    project: &str,
    name: &str,
    id: u64,
    target: MailTarget,
) -> Result<bool, String> {
    let proxy = mail_proxy(s, project, name, id, Some(target)).map_err(|e| e.to_string())?;
    settle(&proxy, || {
        mail::check(project, name, 20).map_err(|e| e.to_string())
    })
}

/// Whether the proxies changed, once `check` saw them greet. Proxies already in place are checked too: an earlier pass
/// may have moved them and then found that they do not reach the target.
fn settle(proxy: &Value, check: impl FnOnce() -> Result<(), String>) -> Result<bool, String> {
    if proxy["status"] == "skipped" {
        return Ok(false);
    }
    check()?;
    Ok(proxy["status"] == "applied")
}

/// Switches this `app-dev` node to `target` when it does not use it yet; `full` checks every container again. Answers
/// `{status, target}` with `status` `unchanged`, `switched`, `waiting` (the holder does not answer: nothing changed) or
/// `pending` (`problems` names what still uses the old target). The caller holds the role lock.
pub(in crate::executor) fn switch(
    ctx: &Context,
    s: &Settings,
    target: MailTarget,
    full: bool,
) -> Result<Value, String> {
    switch_with(&mailpit::Files::of(s), &mut Live { ctx, s }, target, full)
}

fn switch_with(
    files: &mailpit::Files,
    node: &mut impl Node,
    target: MailTarget,
    full: bool,
) -> Result<Value, String> {
    let switched = files.switched() == Some(target);
    if switched && !full {
        return Ok(json!({"status": "unchanged", "target": target}));
    }
    if !node.answers(target) {
        return Ok(json!({
            "status": "waiting",
            "target": target,
            "reason": "mail.smtp_unreachable",
        }));
    }
    if !switched {
        store(files, target, false)?;
    }
    node.open()?;
    let pass = node.retarget(target)?;
    if !pass.problems.is_empty() {
        store(files, target, false)?;
        return Ok(json!({
            "status": "pending",
            "target": target,
            "containers": pass.changed,
            "problems": pass.problems,
        }));
    }
    // On the holder itself the unit is the fleet's Mailpit.
    let removed = !switched && !files.holds() && node.remove_own()?;
    if !switched {
        node.open()?;
        store(files, target, true)?;
    }
    let changed = !switched || !pass.changed.is_empty();
    Ok(json!({
        "status": if changed { "switched" } else { "unchanged" },
        "target": target,
        "containers": pass.changed,
        "node_mailpit_removed": removed,
    }))
}

fn store(files: &mailpit::Files, target: MailTarget, switched: bool) -> Result<(), String> {
    let _held = TARGET.lock().unwrap_or_else(PoisonError::into_inner);
    files.store(target, switched)
}

/// The mail target an Instance on this node gets now, given the holder the Gateway `sent`; `None` skips its mail path
/// ([`skipped`]).
///
/// A node that has not switched yet uses its own Mailpit, and the switch moves the Instance with the others. After it,
/// only a present holder counts: with none, a new Instance gets no path to a Mailpit that is gone. A holder the node
/// does not know yet becomes its target here, for the guard ACL and every later rebind.
pub(super) fn for_instance(
    s: &Settings,
    sent: Option<MailTarget>,
) -> Result<Option<MailTarget>, ActionError> {
    let s = s.effective();
    Ok(for_instance_with(&mailpit::Files::of(&s), sent, || {
        open(&s)
    })?)
}

fn for_instance_with(
    files: &mailpit::Files,
    sent: Option<MailTarget>,
    open: impl FnOnce() -> Result<(), String>,
) -> Result<Option<MailTarget>, String> {
    let held = TARGET.lock().unwrap_or_else(PoisonError::into_inner);
    let stored = files.stored().map(|s| s.target);
    if stored.is_none()
        && let Some(own) = files.own()
    {
        return Ok(Some(own));
    }
    if let Some(target) = sent
        && stored != sent
    {
        files.store(target, false)?;
        drop(held);
        open()?;
    }
    Ok(sent)
}

/// The proxy receipt of an Instance with no Mailpit to use.
pub(super) fn skipped() -> Value {
    json!({"status": "skipped", "reason": "no_fleet_mailpit", "units": []})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::mailpit::{
        Files,
        tests::{own_mailpit, target},
    };

    /// A node whose containers and guard ACL are plain values; `log` keeps the order of what the switch did.
    struct Fake<'a> {
        files: &'a Files,
        dir: &'a std::path::Path,
        up: Vec<MailTarget>,
        containers: Vec<(&'static str, Option<MailTarget>)>,
        busy: Vec<&'static str>,
        guard: Vec<MailTarget>,
        log: Vec<&'static str>,
    }

    impl<'a> Fake<'a> {
        fn new(files: &'a Files, dir: &'a std::path::Path) -> Self {
            let now = files.current();
            Self {
                files,
                dir,
                up: vec![],
                containers: vec![("instance-1", now), ("instance-2", now)],
                busy: vec![],
                guard: files.open(),
                log: vec![],
            }
        }
    }

    impl Node for Fake<'_> {
        fn answers(&mut self, target: MailTarget) -> bool {
            self.up.contains(&target)
        }
        fn open(&mut self) -> Result<(), String> {
            self.log.push("guard");
            self.guard = self.files.open();
            Ok(())
        }
        fn retarget(&mut self, target: MailTarget) -> Result<Pass, String> {
            self.log.push("containers");
            let mut pass = Pass::default();
            for (name, at) in &mut self.containers {
                // The old and the new target are both open while containers move.
                assert!(at.is_none_or(|at| !self.up.contains(&at) || self.guard.contains(&at)));
                assert!(self.guard.contains(&target));
                if self.busy.contains(name) {
                    pass.problems.push(format!("{name}: instance.busy"));
                } else if *at != Some(target) {
                    *at = Some(target);
                    pass.changed.push((*name).into());
                }
            }
            Ok(pass)
        }
        fn remove_own(&mut self) -> Result<bool, String> {
            self.log.push("remove");
            Ok(std::fs::remove_file(self.dir.join("mailpit.env")).is_ok())
        }
    }

    fn fleet() -> MailTarget {
        target("10.44.0.17", 1025)
    }

    fn own() -> MailTarget {
        target("10.253.0.1", 1125)
    }

    #[test]
    fn a_node_moves_every_container_before_its_own_mailpit_goes() {
        let dir = tempfile::tempdir().unwrap();
        own_mailpit(dir.path(), "10.253.0.1:1125");
        let files = Files::in_folder(dir.path());
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![own(), fleet()];

        let out = switch_with(&files, &mut node, fleet(), false).unwrap();
        assert_eq!(out["status"], "switched", "{out}");
        assert_eq!(out["containers"], json!(["instance-1", "instance-2"]));
        assert_eq!(out["node_mailpit_removed"], true);
        assert_eq!(node.log, ["guard", "containers", "remove", "guard"]);
        assert_eq!(node.guard, [fleet()]);
        assert_eq!(files.switched(), Some(fleet()));

        // Again, and again in full: nothing changes.
        node.log.clear();
        let out = switch_with(&files, &mut node, fleet(), false).unwrap();
        assert_eq!(out["status"], "unchanged", "{out}");
        assert!(node.log.is_empty());
        let out = switch_with(&files, &mut node, fleet(), true).unwrap();
        assert_eq!(out["status"], "unchanged", "{out}");
        assert_eq!(node.log, ["guard", "containers"]);
        assert_eq!(files.switched(), Some(fleet()));
    }

    #[test]
    fn a_holder_that_does_not_answer_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        own_mailpit(dir.path(), "10.253.0.1:1125");
        let files = Files::in_folder(dir.path());
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![own()];
        let out = switch_with(&files, &mut node, fleet(), true).unwrap();
        assert_eq!(out["status"], "waiting", "{out}");
        assert_eq!(out["reason"], "mail.smtp_unreachable");
        assert!(node.log.is_empty());
        assert_eq!(files.current(), Some(own()));
        assert_eq!(files.stored(), None);
    }

    #[test]
    fn a_busy_container_keeps_the_nodes_own_mailpit_until_the_next_converge() {
        let dir = tempfile::tempdir().unwrap();
        own_mailpit(dir.path(), "10.253.0.1:1125");
        let files = Files::in_folder(dir.path());
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![own(), fleet()];
        node.busy = vec!["instance-2"];
        let out = switch_with(&files, &mut node, fleet(), false).unwrap();
        assert_eq!(out["status"], "pending", "{out}");
        assert_eq!(out["problems"], json!(["instance-2: instance.busy"]));
        assert_eq!(node.log, ["guard", "containers"]);
        assert_eq!((files.own(), files.switched()), (Some(own()), None));
        assert_eq!(node.guard, [fleet(), own()]);

        node.busy.clear();
        let out = switch_with(&files, &mut node, fleet(), false).unwrap();
        assert_eq!(out["status"], "switched", "{out}");
        assert_eq!(out["containers"], json!(["instance-2"]));
        assert_eq!((files.own(), files.switched()), (None, Some(fleet())));
    }

    #[test]
    fn proxies_an_earlier_pass_moved_still_have_to_greet() {
        let unreachable = || Err("instance.mail_unreachable".to_owned());
        for status in ["applied", "unchanged"] {
            assert!(settle(&json!({"status": status}), unreachable).is_err());
        }
        assert_eq!(settle(&json!({"status": "applied"}), || Ok(())), Ok(true));
        assert_eq!(
            settle(&json!({"status": "unchanged"}), || Ok(())),
            Ok(false)
        );
        // Ports or units that are not Orbit's never carried mail through Orbit.
        assert_eq!(settle(&skipped(), unreachable), Ok(false));
    }

    #[test]
    fn a_reassigned_holder_becomes_the_target_and_a_stale_one_goes() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        files.store(fleet(), true).unwrap();
        let next = target("10.44.0.21", 1025);
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![next];
        let out = switch_with(&files, &mut node, next, false).unwrap();
        assert_eq!(out["status"], "switched", "{out}");
        assert_eq!(out["node_mailpit_removed"], false);
        assert_eq!(node.guard, [next]);
        assert!(node.containers.iter().all(|(_, at)| *at == Some(next)));
        assert_eq!(files.switched(), Some(next));
    }

    #[test]
    fn a_holder_that_is_app_dev_too_keeps_its_mailpit() {
        let dir = tempfile::tempdir().unwrap();
        own_mailpit(dir.path(), "10.44.0.17:1025");
        std::fs::write(dir.path().join(mailpit::ROLE), "digest").unwrap();
        let files = Files::in_folder(dir.path());
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![fleet()];
        switch_with(&files, &mut node, fleet(), false).unwrap();
        assert_eq!(node.log, ["guard", "containers", "guard"]);
        assert!(dir.path().join("mailpit.env").exists());
    }

    #[test]
    fn a_new_instance_gets_the_nodes_own_mailpit_the_holder_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        let unopened = || -> Result<(), String> { panic!("the guard already admits it") };
        // No Mailpit anywhere, such as a nested fleet without a holder.
        assert_eq!(for_instance_with(&files, None, unopened), Ok(None));

        // Before the switch the node's own serves, whether a holder exists or not.
        own_mailpit(dir.path(), "10.253.0.1:1125");
        for sent in [None, Some(fleet())] {
            assert_eq!(for_instance_with(&files, sent, unopened), Ok(Some(own())));
        }
        assert_eq!(files.stored(), None);

        // After it only a present holder counts; existing containers keep the stored target.
        std::fs::remove_file(dir.path().join("mailpit.env")).unwrap();
        files.store(fleet(), true).unwrap();
        assert_eq!(
            for_instance_with(&files, Some(fleet()), unopened),
            Ok(Some(fleet()))
        );
        assert_eq!(for_instance_with(&files, None, unopened), Ok(None));
        assert_eq!(files.current(), Some(fleet()));

        // A holder the node has not seen is opened and stored, and the next converge still moves the others.
        let next = target("10.44.0.21", 1025);
        let mut opened = false;
        let got = for_instance_with(&files, Some(next), || {
            opened = true;
            Ok(())
        });
        assert_eq!((got, opened), (Ok(Some(next)), true));
        assert_eq!((files.current(), files.switched()), (Some(next), None));
    }
}
