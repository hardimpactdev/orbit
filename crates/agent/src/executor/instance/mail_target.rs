//! Where development mail goes: the switch of an `app-dev` node to the fleet's Mailpit, and the target one Instance gets.
//!
//! The Gateway sends the active `mail-dev` holder's SMTP listener. Until it sends one that answers, nothing changes: the
//! node keeps its own Mailpit, if it still has one, and every proxy keeps its target. Then, in this order, so mail never
//! has nowhere to go: the guard ACL opens the new target beside the old one, each container proves it reaches the target
//! before its proxies move, the target becomes the one later rebinds use, the node's own Mailpit goes, and the guard ACL
//! keeps only the new target. A container that could not move keeps the target it had and holds the rest back; the node
//! reports itself settled only at the end, so the next converge continues.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use orbit_proto::{ActionError, MailTarget};
use serde_json::{Value, json};

use super::{
    Context, FLAVOR, Settings, dev_container_names, dev_projects, incus, instances, mail,
    mail_proxy, nested_project, rebind, reconcile_dev_containers_with, wait_systemd,
};
use crate::executor::roles::{
    self, access,
    mailpit::{self, Stored},
};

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

impl Live<'_> {
    fn files(&self) -> mailpit::Files {
        mailpit::Files::of(self.s)
    }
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
                        move_guest(
                            &mut Container {
                                s: &self.ctx.roles,
                                project: &project,
                                name,
                                id,
                            },
                            target,
                        )
                    } else {
                        // It takes the target when it wakes, as a frozen one does ([`after_wake`]).
                        Ok(false)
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
        let report = roles::run(&mailpit::uninstall_own(self.s, self.files().holds()))?;
        Ok(report.iter().any(|step| step["changed"] == true))
    }
}

/// Opens the way from the containers to what [`mailpit::Files::open`] names: an external UFW's forwarding and the guard
/// ACL.
fn open(s: &Settings) -> Result<(), String> {
    if let Some(gateway) = access::bridge_gateway(s)? {
        orbit_firewall::ufw_shim::ensure_bridge(&instances::bridge(s), s.wireguard_interface())?;
        access::guard_converge(s, FLAVOR, gateway)?;
    }
    Ok(())
}

/// One running container's side of a move.
trait Guest {
    /// Where its proxies forward to now.
    fn installed(&mut self) -> Result<Option<MailTarget>, String>;
    /// Whether `target` greets a connection from inside the container.
    fn reaches(&mut self, target: MailTarget) -> bool;
    /// Installs its proxies or points them at `target`: [`mail::proxy`]'s receipt.
    fn proxy(&mut self, target: MailTarget) -> Result<Value, String>;
    /// Checks that both proxies greet.
    fn check(&mut self) -> Result<(), String>;
}

struct Container<'a> {
    s: &'a Settings,
    project: &'a str,
    name: &'a str,
    id: u64,
}

impl Guest for Container<'_> {
    fn installed(&mut self) -> Result<Option<MailTarget>, String> {
        mail::installed(self.project, self.name, &self.s.prefix)
    }

    fn reaches(&mut self, target: MailTarget) -> bool {
        mail::greets(
            self.project,
            self.name,
            &target.address.to_string(),
            target.port,
        )
    }

    fn proxy(&mut self, target: MailTarget) -> Result<Value, String> {
        mail_proxy(self.s, self.project, self.name, self.id, Some(target))
            .map_err(|e| e.to_string())
    }

    fn check(&mut self) -> Result<(), String> {
        mail::check(self.project, self.name, 20).map_err(|e| e.to_string())
    }
}

/// Moves a running container's proxies to `target`, only once the container itself reaches it: the node reaching the
/// holder says nothing about the path through the bridge. When the moved proxies do not greet, they go back to where
/// they pointed. Answers whether they changed. A container whose ports or units are not Orbit's keeps them.
fn move_guest(guest: &mut impl Guest, target: MailTarget) -> Result<bool, String> {
    let before = guest.installed()?;
    if !guest.reaches(target) {
        return Err(format!(
            "instance.mail_unreachable: the container does not reach {target}; its mail path is unchanged"
        ));
    }
    let moved = guest.proxy(target).and_then(|proxy| {
        if proxy["status"] == "skipped" {
            return Ok(false);
        }
        guest.check()?;
        Ok(proxy["status"] == "applied")
    });
    match (moved, before.filter(|before| *before != target)) {
        (Err(error), Some(before)) => match guest.proxy(before) {
            Ok(_) => Err(error),
            Err(restore) => Err(format!("{error}; restoring {before} failed: {restore}")),
        },
        (moved, _) => moved,
    }
}

/// Switches this `app-dev` node to `target` when work for it is outstanding; `full` checks every container again.
/// Answers `{status, target}` with `status` `unchanged`, `switched`, `waiting` (the holder does not answer: nothing
/// changed) or `pending` (`problems` names what could not move and keeps its target). The caller holds the role lock.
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
    let settled = files.settled() == Some(target);
    if settled && !full {
        return Ok(json!({"status": "unchanged", "target": target}));
    }
    if !node.answers(target) {
        return Ok(json!({
            "status": "waiting",
            "target": target,
            "reason": "mail.smtp_unreachable",
        }));
    }
    if !settled {
        update(files, |stored| {
            stored.next = (stored.target != Some(target)).then_some(target);
            stored.settled = false;
        })?;
    }
    node.open()?;
    let pass = node.retarget(target)?;
    if !pass.problems.is_empty() {
        update(files, |stored| stored.settled = false)?;
        return Ok(json!({
            "status": "pending",
            "target": target,
            "containers": pass.changed,
            "problems": pass.problems,
        }));
    }
    let mut removed = false;
    if !settled {
        // Every running container proved the target, so later wakes and imports may use it.
        update(files, |stored| {
            stored.target = Some(target);
            stored.next = None;
        })?;
        removed = node.remove_own()?;
        node.open()?;
        update(files, |stored| stored.settled = true)?;
    }
    let changed = !settled || !pass.changed.is_empty();
    Ok(json!({
        "status": if changed { "switched" } else { "unchanged" },
        "target": target,
        "containers": pass.changed,
        "node_mailpit_removed": removed,
    }))
}

fn update(files: &mailpit::Files, change: impl FnOnce(&mut Stored)) -> Result<(), String> {
    let _held = TARGET.lock().unwrap_or_else(PoisonError::into_inner);
    let mut stored = files.stored();
    change(&mut stored);
    files.store(stored)
}

/// The mail target an Instance on this node gets now, given the holder the Gateway `sent`; `None` skips its mail path
/// ([`skipped`]).
///
/// A node that has not switched yet uses its own Mailpit, and the switch moves the Instance with the others. After it,
/// only a present holder counts: with none, a new Instance gets no path to a Mailpit that is gone, and the node is no
/// longer settled, so the converge that finds a holder again, at the same address too, installs the path. A holder the
/// node does not know yet becomes its target here, for the guard ACL and every later rebind: the one before it is gone.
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
    let stored = files.stored();
    if stored.target.is_none()
        && let Some(own) = files.own()
    {
        return Ok(Some(own));
    }
    match sent {
        None if stored.settled => update(files, |stored| stored.settled = false)?,
        Some(target) if stored.target != sent => {
            update(files, |stored| {
                *stored = Stored {
                    target: Some(target),
                    next: None,
                    settled: false,
                }
            })?;
            open()?;
        }
        _ => {}
    }
    Ok(sent)
}

/// What a container that just woke needs: a switch skipped it while it slept.
#[derive(Debug, PartialEq, Eq)]
enum Woken {
    /// Its proxies move to the node's target.
    Move(MailTarget),
    /// It was made while there was no Mailpit to use, or came from such a node: it gets both proxies.
    Install(MailTarget),
    Leave,
}

/// `installed` is where the container's own proxies point, if it has them. Only a settled target is known to have a
/// holder: without one, a container that was skipped stays without a path.
fn woken(files: &mailpit::Files, installed: Option<MailTarget>) -> Woken {
    match (installed, files.current(), files.settled()) {
        (Some(at), Some(target), _) if at != target => Woken::Move(target),
        (None, _, Some(target)) => Woken::Install(target),
        _ => Woken::Leave,
    }
}

/// Brings the mail path of container `name` up to the node's target once it woke. `.env` stays as written, and so does a
/// unit or port that is not Orbit's.
pub(super) fn after_wake(
    ctx: &Context,
    project: &str,
    name: &str,
    id: u64,
) -> Result<bool, String> {
    let s = ctx.roles.effective();
    let files = mailpit::Files::of(&s);
    match woken(&files, mail::installed(project, name, &s.prefix)?) {
        Woken::Leave => Ok(false),
        Woken::Move(target) => rebind::mail_services(&s.prefix, project, name, target),
        Woken::Install(target) => {
            // A container that booted answers its web port before systemd is up.
            wait_systemd(project, name)?;
            let proxy =
                mail_proxy(&s, project, name, id, Some(target)).map_err(|e| e.to_string())?;
            Ok(proxy["status"] == "applied")
        }
    }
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
        tests::{own_mailpit, settled, target},
    };

    /// A container as plain values. `path` says whether it reaches the fleet's Mailpit; the node always does.
    #[derive(Clone)]
    struct Box {
        name: &'static str,
        at: Option<MailTarget>,
        asleep: bool,
        busy: bool,
        path: bool,
        /// Its proxies greet from any target once moved.
        greets: bool,
        foreign: bool,
        moves: Vec<MailTarget>,
    }

    impl Box {
        fn new(name: &'static str, at: Option<MailTarget>) -> Self {
            Self {
                name,
                at,
                asleep: false,
                busy: false,
                path: true,
                greets: true,
                foreign: false,
                moves: vec![],
            }
        }

        fn wake(&mut self, files: &Files) {
            self.asleep = false;
            match woken(files, self.at) {
                Woken::Leave => {}
                Woken::Move(target) => self.at = Some(target),
                Woken::Install(target) => {
                    self.proxy(target).unwrap();
                }
            }
        }
    }

    impl Guest for Box {
        fn installed(&mut self) -> Result<Option<MailTarget>, String> {
            Ok(self.at)
        }
        fn reaches(&mut self, _: MailTarget) -> bool {
            self.path
        }
        fn proxy(&mut self, target: MailTarget) -> Result<Value, String> {
            if self.foreign {
                return Ok(json!({"status": "skipped", "reason": "mail_unit_conflict"}));
            }
            let status = if self.at == Some(target) {
                "unchanged"
            } else {
                self.moves.push(target);
                self.at = Some(target);
                "applied"
            };
            Ok(json!({"status": status}))
        }
        fn check(&mut self) -> Result<(), String> {
            if self.greets {
                Ok(())
            } else {
                Err("instance.mail_unreachable".into())
            }
        }
    }

    /// A node as plain values; `log` keeps the order of what the switch did.
    struct Fake<'a> {
        files: &'a Files,
        dir: &'a std::path::Path,
        up: Vec<MailTarget>,
        containers: Vec<Box>,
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
                containers: vec![Box::new("instance-1", now), Box::new("instance-2", now)],
                guard: files.open(),
                log: vec![],
            }
        }

        fn targets(&self) -> Vec<Option<MailTarget>> {
            self.containers.iter().map(|c| c.at).collect()
        }

        fn switch(&mut self, target: MailTarget, full: bool) -> Value {
            let files = self.files;
            switch_with(files, self, target, full).unwrap()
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
            assert!(self.guard.contains(&target));
            let mut pass = Pass::default();
            for guest in self.containers.iter_mut().filter(|c| !c.asleep) {
                // The old and the new target are both open while containers move.
                assert!(guest.at.is_none_or(|at| self.guard.contains(&at)));
                if guest.busy {
                    pass.problems.push(format!("{}: instance.busy", guest.name));
                    continue;
                }
                match move_guest(guest, target) {
                    Ok(true) => pass.changed.push(guest.name.into()),
                    Ok(false) => {}
                    Err(error) => pass.problems.push(format!("{}: {error}", guest.name)),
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

    /// A folder with the node's own Mailpit in it.
    fn legacy() -> (tempfile::TempDir, Files) {
        let dir = tempfile::tempdir().unwrap();
        own_mailpit(dir.path(), "10.253.0.1:1125");
        let files = Files::in_folder(dir.path());
        (dir, files)
    }

    fn unopened() -> Result<(), String> {
        panic!("the guard already admits it")
    }

    #[test]
    fn a_node_moves_every_container_before_its_own_mailpit_goes() {
        let (dir, files) = legacy();
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![own(), fleet()];

        let out = node.switch(fleet(), false);
        assert_eq!(out["status"], "switched", "{out}");
        assert_eq!(out["containers"], json!(["instance-1", "instance-2"]));
        assert_eq!(out["node_mailpit_removed"], true);
        assert_eq!(node.log, ["guard", "containers", "remove", "guard"]);
        assert_eq!(node.guard, [fleet()]);
        assert_eq!(files.settled(), Some(fleet()));

        // Again, and again in full: nothing changes.
        node.log.clear();
        let out = node.switch(fleet(), false);
        assert_eq!(out["status"], "unchanged", "{out}");
        assert!(node.log.is_empty());
        let out = node.switch(fleet(), true);
        assert_eq!(out["status"], "unchanged", "{out}");
        assert_eq!(node.log, ["guard", "containers"]);
        assert_eq!(files.settled(), Some(fleet()));
    }

    #[test]
    fn a_holder_that_does_not_answer_changes_nothing() {
        let (dir, files) = legacy();
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![own()];
        let out = node.switch(fleet(), true);
        assert_eq!(out["status"], "waiting", "{out}");
        assert_eq!(out["reason"], "mail.smtp_unreachable");
        assert!(node.log.is_empty());
        assert_eq!(files.current(), Some(own()));
        assert_eq!(files.stored(), Stored::default());
    }

    /// The node reaches the holder and a container does not, as behind a firewall that only refuses forwarding: its
    /// proxies are never touched, on any retry, and the node's own Mailpit keeps taking its mail.
    #[test]
    fn a_container_that_does_not_reach_the_holder_keeps_its_mail_path() {
        let (dir, files) = legacy();
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![own(), fleet()];
        for guest in &mut node.containers {
            guest.path = false;
        }
        for _ in 0..2 {
            let out = node.switch(fleet(), false);
            assert_eq!(out["status"], "pending", "{out}");
            assert_eq!(out["problems"].as_array().unwrap().len(), 2);
            assert_eq!(node.targets(), [Some(own()), Some(own())]);
            assert!(node.containers.iter().all(|c| c.moves.is_empty()));
            assert!(!node.log.contains(&"remove"));
            // A wake or an import meanwhile uses what works, not what is being tried.
            assert_eq!((files.own(), files.current()), (Some(own()), Some(own())));
            assert_eq!(node.guard, [fleet(), own()]);
        }
        for guest in &mut node.containers {
            guest.path = true;
        }
        assert_eq!(node.switch(fleet(), false)["status"], "switched");
        assert_eq!(node.targets(), [Some(fleet()), Some(fleet())]);
    }

    #[test]
    fn proxies_that_do_not_greet_after_the_move_go_back() {
        let mut guest = Box::new("instance-1", Some(own()));
        guest.greets = false;
        assert!(move_guest(&mut guest, fleet()).is_err());
        assert_eq!(guest.at, Some(own()));
        assert_eq!(guest.moves, [fleet(), own()]);
        // Proxies already in place are checked too: an earlier pass may have been cut off before its check.
        let mut placed = Box::new("instance-1", Some(fleet()));
        placed.greets = false;
        assert!(move_guest(&mut placed, fleet()).is_err());
        // Units that are not Orbit's never carried mail through Orbit, and block nothing.
        let mut foreign = Box::new("instance-1", None);
        (foreign.foreign, foreign.greets) = (true, false);
        assert_eq!(move_guest(&mut foreign, fleet()), Ok(false));
    }

    #[test]
    fn a_busy_container_keeps_the_nodes_own_mailpit_until_the_next_converge() {
        let (dir, files) = legacy();
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![own(), fleet()];
        node.containers[1].busy = true;
        let out = node.switch(fleet(), false);
        assert_eq!(out["status"], "pending", "{out}");
        assert_eq!(out["problems"], json!(["instance-2: instance.busy"]));
        assert_eq!(node.log, ["guard", "containers"]);
        assert_eq!((files.own(), files.settled()), (Some(own()), None));
        assert_eq!(node.guard, [fleet(), own()]);

        node.containers[1].busy = false;
        let out = node.switch(fleet(), false);
        assert_eq!(out["status"], "switched", "{out}");
        assert_eq!(out["containers"], json!(["instance-2"]));
        assert_eq!((files.own(), files.settled()), (None, Some(fleet())));
    }

    /// `mail-dev` lands on a node that runs its own Mailpit: until every container moved, a busy one included, the own
    /// one keeps running beside it, and only then goes.
    #[test]
    fn a_holder_that_is_app_dev_too_keeps_both_mailpits_until_it_switched() {
        let (dir, files) = legacy();
        std::fs::write(dir.path().join(mailpit::ROLE), "digest").unwrap();
        assert!(files.holds());
        assert_eq!(files.own(), Some(own()));
        assert_eq!(
            for_instance_with(&files, Some(fleet()), unopened),
            Ok(Some(own()))
        );
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![own(), fleet()];
        node.containers[0].busy = true;
        assert_eq!(node.switch(fleet(), false)["status"], "pending");
        assert_eq!(node.targets(), [Some(own()), Some(fleet())]);
        assert_eq!(files.own(), Some(own()));
        node.containers[0].busy = false;
        assert_eq!(node.switch(fleet(), false)["status"], "switched");
        assert_eq!(files.own(), None);
        assert!(files.holds(), "the fleet's Mailpit stays");
    }

    #[test]
    fn a_reassigned_holder_becomes_the_target_and_a_stale_one_goes() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        files.store(settled(fleet())).unwrap();
        let next = target("10.44.0.21", 1025);
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![next];
        let out = node.switch(next, false);
        assert_eq!(out["status"], "switched", "{out}");
        assert_eq!(out["node_mailpit_removed"], false);
        assert_eq!(node.guard, [next]);
        assert_eq!(node.targets(), [Some(next), Some(next)]);
        assert_eq!(files.settled(), Some(next));
    }

    #[test]
    fn a_new_instance_gets_the_nodes_own_mailpit_the_holder_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        // No Mailpit anywhere, such as a nested fleet without a holder.
        assert_eq!(for_instance_with(&files, None, unopened), Ok(None));

        // Before the switch the node's own serves, whether a holder exists or not.
        own_mailpit(dir.path(), "10.253.0.1:1125");
        for sent in [None, Some(fleet())] {
            assert_eq!(for_instance_with(&files, sent, unopened), Ok(Some(own())));
        }
        assert_eq!(files.stored(), Stored::default());

        // After it only a present holder counts; existing containers keep the stored target.
        std::fs::remove_file(dir.path().join("mailpit.env")).unwrap();
        files.store(settled(fleet())).unwrap();
        assert_eq!(
            for_instance_with(&files, Some(fleet()), unopened),
            Ok(Some(fleet()))
        );
        assert_eq!(files.settled(), Some(fleet()));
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
        assert_eq!((files.current(), files.settled()), (Some(next), None));
    }

    /// Made without a holder, asleep through the switch: the wake gives it both proxies.
    #[test]
    fn an_instance_skipped_and_asleep_at_the_switch_gets_its_proxies_when_it_wakes() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        let mut node = Fake::new(&files, dir.path());
        assert_eq!(for_instance_with(&files, None, unopened), Ok(None));
        // Without a holder a wake has nothing to install.
        node.containers[0].asleep = true;
        node.containers[0].wake(&files);
        assert_eq!(node.targets(), [None, None]);

        for (guest, foreign) in node.containers.iter_mut().zip([false, true]) {
            (guest.asleep, guest.foreign) = (true, foreign);
        }
        node.up = vec![fleet()];
        assert_eq!(node.switch(fleet(), false)["status"], "switched");
        assert_eq!(node.targets(), [None, None]);
        for guest in &mut node.containers {
            guest.wake(&files);
        }
        assert_eq!(
            node.targets(),
            [Some(fleet()), None],
            "a foreign unit stays"
        );
    }

    /// The holder goes and comes back at the same address; an ordinary converge finds the Instance made in between.
    #[test]
    fn an_instance_made_while_the_holder_was_gone_is_found_when_it_returns_at_the_same_address() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        files.store(settled(fleet())).unwrap();
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![fleet()];
        assert_eq!(for_instance_with(&files, None, unopened), Ok(None));
        node.containers.push(Box::new("instance-3", None));
        // The observer no longer reports the target, so the Gateway converges app-dev once a holder is back.
        assert_eq!((files.settled(), files.current()), (None, Some(fleet())));
        // Until then a skipped container that wakes stays without a path to a Mailpit that is gone.
        node.containers[2].asleep = true;
        node.containers[2].wake(&files);
        assert_eq!(node.containers[2].at, None);

        let out = node.switch(fleet(), false);
        assert_eq!(out["status"], "switched", "{out}");
        assert_eq!(out["containers"], json!(["instance-3"]));
        assert_eq!(files.settled(), Some(fleet()));
    }
}
