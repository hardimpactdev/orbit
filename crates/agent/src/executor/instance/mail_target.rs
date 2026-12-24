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
    mail_proxy, nested_project, reconcile_dev_containers_with, wait_systemd,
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
                        Ok(Value::Null)
                    };
                    match moved {
                        Ok(proxy) if proxy["status"] == "applied" => {
                            pass.changed.push(format!("{project}/{name}"));
                        }
                        Ok(_) => {}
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
pub(super) trait Guest {
    /// Where its proxies forward to now.
    fn installed(&mut self) -> Result<Option<MailTarget>, String>;
    /// Whether `target` greets a connection from inside the container.
    fn reaches(&mut self, target: MailTarget) -> bool;
    /// Installs its proxies or points them at `target`: [`mail::proxy`]'s receipt.
    fn proxy(&mut self, target: MailTarget) -> Result<Value, ActionError>;
    /// Checks that both proxies greet.
    fn check(&mut self) -> Result<(), ActionError>;
    /// Records the ports without a unit before [`Self::proxy`] installs there first ([`mail::claim`]).
    fn claim(&mut self) -> Result<(), String>;
    /// The proxies greeted: nothing is on record any more.
    fn keep(&mut self) -> Result<(), String>;
    /// Closes the ports on record. Answers whether there were any ([`mail::give_back`]).
    fn give_back(&mut self) -> Result<bool, String>;
}

struct Container<'a> {
    s: &'a Settings,
    project: &'a str,
    name: &'a str,
    id: u64,
}

impl Container<'_> {
    fn place(&self) -> mail::Place<'_> {
        mail::Place {
            prefix: &self.s.prefix,
            state: &self.s.state,
            instance_id: self.id,
        }
    }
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

    fn proxy(&mut self, target: MailTarget) -> Result<Value, ActionError> {
        mail_proxy(self.s, self.project, self.name, self.id, target)
    }

    fn check(&mut self) -> Result<(), ActionError> {
        mail::check(self.project, self.name, 20)
    }

    fn claim(&mut self) -> Result<(), String> {
        mail::claim(self.project, self.name, &self.place())
    }

    fn keep(&mut self) -> Result<(), String> {
        mail::keep(&self.s.state, self.id)
    }

    fn give_back(&mut self) -> Result<bool, String> {
        mail::give_back(self.project, self.name, &self.place())
    }
}

/// The code of a mail path that does not reach its Mailpit.
const UNREACHABLE: &str = "instance.mail_unreachable";

/// Moves a running container's proxies to `target`, only once the container itself reaches it: the node reaching the
/// holder says nothing about the path through the bridge. Then as [`install`].
fn move_guest(guest: &mut impl Guest, target: MailTarget) -> Result<Value, ActionError> {
    let before = guest.installed()?;
    if guest.reaches(target) {
        return install(guest, before, target);
    }
    let error = ActionError::coded(
        UNREACHABLE,
        format_args!("the container does not reach {target}; its mail path is unchanged"),
    );
    // Only sockets an earlier first installation could not take back are on record here.
    Err(match guest.give_back() {
        Ok(_) => error,
        Err(left) => still_open(&error, &left),
    })
}

/// Points the proxies at `target` and checks them. When they do not greet, the container has the mail path it had
/// `before`: proxies go back to where they pointed, and a first installation leaves no socket of its own. Answers
/// [`mail::proxy`]'s receipt. A container whose ports or units are not Orbit's keeps them.
fn install(
    guest: &mut impl Guest,
    before: Option<MailTarget>,
    target: MailTarget,
) -> Result<Value, ActionError> {
    if before.is_none() {
        guest.claim()?;
    }
    let installed = guest.proxy(target).and_then(|proxy| {
        if proxy["status"] == "skipped" {
            guest.give_back()?;
        } else {
            guest.check()?;
            guest.keep()?;
        }
        Ok(proxy)
    });
    let Err(error) = installed else {
        return installed;
    };
    match guest.give_back() {
        Ok(true) => return Err(error),
        Ok(false) => {}
        Err(left) => return Err(still_open(&error, &left)),
    }
    if let Some(before) = before.filter(|before| *before != target)
        && let Err(restore) = guest.proxy(before)
    {
        return Err(
            error.map_message(|text| format!("{text}; restoring {before} failed: {restore}"))
        );
    }
    Err(error)
}

/// The failure of a first installation whose sockets could not be closed. It is not [`UNREACHABLE`]: that code promises
/// an unchanged mail path. The next run closes them or proves them.
fn still_open(error: &ActionError, left: &str) -> ActionError {
    ActionError::from(format!(
        "{}; closing the new mail sockets failed: {left}",
        error.message()
    ))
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
        return Ok(pending(target, &pass.changed, &pass.problems));
    }
    let mut removed = false;
    let mut changed = pass.changed;
    if !settled {
        // Every running container proved the target, so later wakes and imports may use it.
        update(files, |stored| {
            stored.target = Some(target);
            stored.next = None;
        })?;
        // One that woke since its turn in the first pass still took the old target.
        let late = node.retarget(target)?;
        changed.extend(late.changed);
        if !late.problems.is_empty() {
            return Ok(pending(target, &changed, &late.problems));
        }
        removed = node.remove_own()?;
        node.open()?;
        update(files, |stored| stored.settled = true)?;
    }
    let switched = !settled || !changed.is_empty();
    Ok(json!({
        "status": if switched { "switched" } else { "unchanged" },
        "target": target,
        "containers": changed,
        "node_mailpit_removed": removed,
    }))
}

fn pending(target: MailTarget, changed: &[String], problems: &[String]) -> Value {
    json!({
        "status": "pending",
        "target": target,
        "containers": changed,
        "problems": problems,
    })
}

fn update(files: &mailpit::Files, change: impl FnOnce(&mut Stored)) -> Result<(), String> {
    let _held = TARGET.lock().unwrap_or_else(PoisonError::into_inner);
    let mut stored = files.stored();
    change(&mut stored);
    files.store(stored)
}

/// The Mailpit an Instance on this node uses now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Choice {
    /// There is none: its mail path is skipped.
    Nothing,
    /// The node's own, from before the fleet's.
    Own(MailTarget),
    /// The holder the Gateway named. The Instance must reach it itself before anything points there ([`connect`]).
    Fleet(MailTarget),
}

/// Picks the Mailpit for an Instance, given the holder the Gateway `sent`.
///
/// A node that has not switched yet uses its own Mailpit, and the switch moves the Instance with the others. After it,
/// only a present holder counts: with none, a new Instance gets no path to a Mailpit that is gone, and the node is no
/// longer settled, so the converge that finds a holder again, at the same address too, installs the path. A holder the
/// node does not know yet is only opened and tried: the node's target stays until a switch proved the new one.
pub(super) fn choose(s: &Settings, sent: Option<MailTarget>) -> Result<Choice, ActionError> {
    let s = s.effective();
    Ok(choose_with(&mailpit::Files::of(&s), sent, || open(&s))?)
}

fn choose_with(
    files: &mailpit::Files,
    sent: Option<MailTarget>,
    open: impl FnOnce() -> Result<(), String>,
) -> Result<Choice, String> {
    let stored = files.stored();
    if stored.target.is_none()
        && let Some(own) = files.own()
    {
        return Ok(Choice::Own(own));
    }
    let Some(target) = sent else {
        if stored.settled {
            update(files, |stored| stored.settled = false)?;
        }
        return Ok(Choice::Nothing);
    };
    if stored.target != sent {
        if stored.next != sent {
            update(files, |stored| {
                stored.next = sent;
                stored.settled = false;
            })?;
        }
        open()?;
    }
    Ok(Choice::Fleet(target))
}

/// Sets up the mail path of a running Instance to `choice`: [`mail::proxy`]'s receipt. The proxies have to greet, and
/// the fleet's Mailpit the container before them; otherwise the mail path stays as it was ([`install`]), the error is
/// `instance.mail_unreachable`, and for the fleet's the next converge tries again.
pub(super) fn connect(
    s: &Settings,
    project: &str,
    name: &str,
    id: u64,
    choice: Choice,
) -> Result<Value, ActionError> {
    let mut container = Container {
        s,
        project,
        name,
        id,
    };
    connect_with(&mailpit::Files::of(&s.effective()), &mut container, choice)
}

fn connect_with(
    files: &mailpit::Files,
    guest: &mut impl Guest,
    choice: Choice,
) -> Result<Value, ActionError> {
    match choice {
        Choice::Nothing => {
            guest.give_back()?;
            Ok(skipped("no_fleet_mailpit"))
        }
        Choice::Own(target) => {
            let before = guest.installed()?;
            install(guest, before, target)
        }
        Choice::Fleet(target) => {
            let moved = move_guest(guest, target);
            if moved.is_err() {
                update(files, |stored| stored.settled = false)?;
            }
            moved
        }
    }
}

/// [`connect`] for a create, which development mail never fails: a holder that does not greet leaves the Instance
/// without a path (`mail_unreachable`) and its `.env` as written, until a converge installs it.
pub(super) fn connect_new(
    s: &Settings,
    project: &str,
    name: &str,
    id: u64,
    choice: Choice,
) -> Result<Value, ActionError> {
    if let Choice::Own(target) = choice {
        // The node runs it for its containers; the switch checks them all.
        return mail_proxy(s, project, name, id, target);
    }
    skip_unreachable(connect(s, project, name, id, choice))
}

fn skip_unreachable(connected: Result<Value, ActionError>) -> Result<Value, ActionError> {
    match connected {
        Err(error) if error.code() == UNREACHABLE => {
            tracing::warn!(%error, "the Instance starts without a development mail path");
            Ok(skipped("mail_unreachable"))
        }
        connected => connected,
    }
}

/// Where the proxies of a container that just woke have to go, if anything is left to do: a switch skipped it while it
/// slept, it was made or came here without proxies, or an earlier run was cut off (`unfinished`) after it wrote units
/// the running proxies do not use yet. `installed` is where its units point. Without proxies it gets them only from a
/// settled node, whose target is known to have a holder.
fn woken(
    files: &mailpit::Files,
    installed: Option<MailTarget>,
    unfinished: bool,
) -> Option<MailTarget> {
    match installed {
        Some(at) => files
            .target_for(installed)
            .filter(|target| *target != at || unfinished),
        None => files
            .settled()
            .or_else(|| files.current().filter(|_| unfinished)),
    }
}

/// Brings the mail path of container `name` up to its target once it woke, before a visit reaches it. `.env` stays as
/// written, and so does a unit or port that is not Orbit's. A run that fails keeps its activation record and leaves the
/// node unsettled, so the next wake and the next converge finish it.
pub(super) fn after_wake(
    ctx: &Context,
    project: &str,
    name: &str,
    id: u64,
) -> Result<bool, String> {
    let s = ctx.roles.effective();
    let mut container = Container {
        s: &s,
        project,
        name,
        id,
    };
    finish_wake(
        &mailpit::Files::of(&s),
        &mut container,
        mail::unfinished(&s.state, id),
        // A container that booted answers its web port before systemd is up.
        || wait_systemd(project, name),
    )
}

/// [`move_woken`]; whatever stops it, a container that could not even be read included, leaves the node unsettled.
pub(super) fn finish_wake(
    files: &mailpit::Files,
    guest: &mut impl Guest,
    unfinished: bool,
    ready: impl FnOnce() -> Result<(), String>,
) -> Result<bool, String> {
    let moved = move_woken(files, guest, unfinished, ready);
    if moved.is_err() && files.stored().settled {
        update(files, |stored| stored.settled = false)?;
    }
    moved
}

/// Moves the proxies a woken container has. One without any gets them only when it reaches the target itself: the node
/// learns that a holder is gone from its next mail order, not from the holder.
fn move_woken(
    files: &mailpit::Files,
    guest: &mut impl Guest,
    unfinished: bool,
    ready: impl FnOnce() -> Result<(), String>,
) -> Result<bool, String> {
    let installed = guest.installed()?;
    let Some(target) = woken(files, installed, unfinished) else {
        return Ok(false);
    };
    ready()?;
    let proxy = if installed.is_some() {
        guest.proxy(target)
    } else {
        move_guest(guest, target)
    };
    match proxy {
        Ok(proxy) => Ok(proxy["status"] == "applied"),
        Err(error) => Err(error.to_string()),
    }
}

/// The proxy receipt of an Instance that gets no mail path.
fn skipped(reason: &str) -> Value {
    json!({"status": "skipped", "reason": reason, "units": []})
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::copy;
    use super::*;
    use crate::executor::roles::mailpit::{
        Files,
        tests::{own_mailpit, settled, target},
    };

    /// A container as plain values. `path` says whether it reaches the fleet's Mailpit; the node always does.
    #[derive(Debug, Clone)]
    pub struct Box {
        name: &'static str,
        /// Where its units point.
        at: Option<MailTarget>,
        /// Where its running proxies forward to, which a reload brings up to `at`.
        live: Option<MailTarget>,
        /// The activation record a cut-off run left.
        unfinished: bool,
        /// systemd refuses the next reload.
        reload_fails: bool,
        /// Incus does not answer the next read of its units.
        unreadable: bool,
        /// Its systemd is not up in time at the next wake.
        slow_boot: bool,
        asleep: bool,
        busy: bool,
        path: bool,
        /// Its proxies greet from any target once moved.
        greets: bool,
        foreign: bool,
        /// What a first installation has to take back is on record.
        claimed: bool,
        /// systemd does not stop the sockets the next time.
        stuck: bool,
        moves: Vec<MailTarget>,
    }

    impl Box {
        fn new(name: &'static str, at: Option<MailTarget>) -> Self {
            Self {
                name,
                at,
                live: at,
                unfinished: false,
                reload_fails: false,
                unreadable: false,
                slow_boot: false,
                asleep: false,
                busy: false,
                path: true,
                greets: true,
                foreign: false,
                claimed: false,
                stuck: false,
                moves: vec![],
            }
        }

        fn wake(&mut self, files: &Files) -> Result<bool, String> {
            self.asleep = false;
            let unfinished = self.unfinished;
            let slow = std::mem::take(&mut self.slow_boot);
            finish_wake(files, self, unfinished, || {
                if slow {
                    return Err("systemd is not ready".into());
                }
                Ok(())
            })
        }

        /// A stopped container boots: [`rebind::rewrite`] writes its units, and its proxies start from them.
        fn boot(&mut self, files: &Files) {
            if self.at.is_some() {
                self.at = files.target_for(self.at);
                self.live = self.at;
            }
            self.wake(files).unwrap();
        }
    }

    impl Guest for Box {
        fn installed(&mut self) -> Result<Option<MailTarget>, String> {
            if std::mem::take(&mut self.unreadable) {
                return Err("read timed out".into());
            }
            Ok(self.at)
        }
        fn reaches(&mut self, _: MailTarget) -> bool {
            self.path
        }
        /// [`mail::proxy`]: records what it writes, then writes, then activates.
        fn proxy(&mut self, target: MailTarget) -> Result<Value, ActionError> {
            if self.foreign {
                return Ok(json!({"status": "skipped", "reason": "mail_unit_conflict"}));
            }
            if self.at == Some(target) && !self.unfinished {
                return Ok(json!({"status": "unchanged"}));
            }
            self.unfinished = true;
            self.at = Some(target);
            if std::mem::take(&mut self.reload_fails) {
                return Err("daemon-reload: timed out".into());
            }
            self.moves.push(target);
            self.live = Some(target);
            self.unfinished = false;
            Ok(json!({"status": "applied"}))
        }
        fn check(&mut self) -> Result<(), ActionError> {
            if self.greets && self.live == self.at {
                Ok(())
            } else {
                Err(ActionError::coded(UNREACHABLE, "no greeting"))
            }
        }
        fn claim(&mut self) -> Result<(), String> {
            self.claimed |= self.at.is_none();
            Ok(())
        }
        fn keep(&mut self) -> Result<(), String> {
            self.claimed = false;
            Ok(())
        }
        fn give_back(&mut self) -> Result<bool, String> {
            if !self.claimed {
                return Ok(false);
            }
            if std::mem::take(&mut self.stuck) {
                return Err("stop timed out".into());
            }
            (self.at, self.live, self.unfinished, self.claimed) = (None, None, false, false);
            Ok(true)
        }
    }

    /// A container `instance.create` makes from the image on a node that last settled on [`fleet`], given the holder the
    /// Gateway `sent`: its start and its `mail` phase run what the real ones do.
    #[derive(Debug)]
    pub struct Created {
        dir: tempfile::TempDir,
        guest: Box,
        sent: Option<MailTarget>,
        /// The files a copy got from its seed.
        seed: Option<copy::tests::Tree>,
    }

    impl Created {
        /// [`Self::after_settling`], copied from a default whose own proxies forward to [`fleet`].
        pub fn copied(sent: Option<MailTarget>) -> Self {
            Self {
                seed: Some(copy::tests::Tree::with_mail(fleet())),
                ..Self::after_settling(sent)
            }
        }

        pub fn after_settling(sent: Option<MailTarget>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let created = Self {
                guest: Box::new("instance-1", None),
                sent,
                seed: None,
                dir,
            };
            created.files().store(settled(fleet())).unwrap();
            created
        }

        fn files(&self) -> Files {
            Files::in_folder(self.dir.path())
        }

        pub fn start(&mut self) {
            if let Some(seed) = &mut self.seed {
                // A copy is readied while it is stopped, and boots outside a wake.
                copy::prepare_boot_units(seed, "orbit").unwrap();
                return;
            }
            let files = self.files();
            super::super::power::Wake::for_create()
                .converge_mail(|| self.guest.wake(&files))
                .unwrap();
        }

        pub fn set_up_mail(&mut self) -> Result<Value, ActionError> {
            let files = self.files();
            let choice = choose_with(&files, self.sent, || Ok(()))?;
            skip_unreachable(connect_with(&files, &mut self.guest, choice))
        }

        /// Its container reaches the holder, and then its proxies do not greet.
        pub fn silent(mut self) -> Self {
            self.guest.greets = false;
            self
        }

        /// Whether Orbit's sockets listen in it.
        pub fn listens(&self) -> bool {
            self.guest.live.is_some()
        }

        /// The mail addresses it listens on since its first boot, from its seed.
        pub fn inherited(&self) -> Vec<String> {
            self.seed.as_ref().unwrap().listening()
        }

        /// Every target its proxies were ever pointed at.
        pub fn proxied(&self) -> &[MailTarget] {
            &self.guest.moves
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
        /// The container that wakes right after the next pass over the containers.
        wakes_late: Option<usize>,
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
                wakes_late: None,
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
                // The old and the new target are both open while containers move, unless the old Mailpit is gone.
                assert!(
                    guest
                        .at
                        .is_none_or(|at| self.guard.contains(&at) || !self.up.contains(&at))
                );
                if guest.busy {
                    pass.problems.push(format!("{}: instance.busy", guest.name));
                    continue;
                }
                match move_guest(guest, target) {
                    Ok(proxy) if proxy["status"] == "applied" => {
                        pass.changed.push(guest.name.into());
                    }
                    Ok(_) => {}
                    Err(error) => pass.problems.push(format!("{}: {error}", guest.name)),
                }
            }
            if let Some(late) = self.wakes_late.take() {
                self.containers[late].wake(self.files).unwrap();
            }
            Ok(pass)
        }
        fn remove_own(&mut self) -> Result<bool, String> {
            self.log.push("remove");
            Ok(std::fs::remove_file(self.dir.join("mailpit.env")).is_ok())
        }
    }

    pub fn fleet() -> MailTarget {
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
        assert_eq!(
            node.log,
            ["guard", "containers", "containers", "remove", "guard"]
        );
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
        assert_eq!(
            move_guest(&mut foreign, fleet()).unwrap()["status"],
            "skipped"
        );
    }

    /// The container reaches Mailpit itself and then its new proxies do not greet, as on a busy host.
    #[test]
    fn a_first_installation_that_does_not_greet_leaves_no_sockets() {
        let (_dir, files) = legacy();
        for choice in [Choice::Fleet(fleet()), Choice::Own(own())] {
            let mut guest = Box::new("instance-1", None);
            guest.greets = false;
            let error = connect_with(&files, &mut guest, choice).unwrap_err();
            assert_eq!(error.code(), UNREACHABLE);
            assert_eq!((guest.at, guest.live), (None, None));
            assert_eq!(guest.moves.len(), 1, "it was installed and taken back");
            // The next run installs it, and from then on a failure leaves it in place.
            guest.greets = true;
            assert_eq!(
                connect_with(&files, &mut guest, choice).unwrap()["status"],
                "applied"
            );
            guest.greets = false;
            assert!(connect_with(&files, &mut guest, choice).is_err());
            assert!(guest.live.is_some());
        }
    }

    /// The sockets of a first installation cannot be closed either. That is no unchanged mail path, so a create does not
    /// report it as skipped, and the next run knows they never greeted, whatever it finds.
    #[test]
    fn sockets_that_could_not_be_closed_are_closed_by_the_next_run() {
        for (path, choice) in [
            (true, Choice::Fleet(fleet())),
            (false, Choice::Fleet(fleet())),
            (true, Choice::Nothing),
        ] {
            let (_dir, files) = legacy();
            let mut guest = Box::new("instance-1", None);
            (guest.greets, guest.stuck) = (false, true);
            let failed = connect_with(&files, &mut guest, Choice::Fleet(fleet()));
            let error = skip_unreachable(failed).unwrap_err();
            assert_ne!(error.code(), UNREACHABLE);
            assert_eq!(guest.live, Some(fleet()));

            guest.path = path;
            let again = skip_unreachable(connect_with(&files, &mut guest, choice)).unwrap();
            assert_eq!(again["status"], "skipped");
            assert_eq!((guest.at, guest.live), (None, None));
        }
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
            choose_with(&files, Some(fleet()), unopened),
            Ok(Choice::Own(own()))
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
        assert_eq!(choose_with(&files, None, unopened), Ok(Choice::Nothing));

        // Before the switch the node's own serves, whether a holder exists or not.
        own_mailpit(dir.path(), "10.253.0.1:1125");
        for sent in [None, Some(fleet())] {
            assert_eq!(choose_with(&files, sent, unopened), Ok(Choice::Own(own())));
        }
        assert_eq!(files.stored(), Stored::default());

        // After it only a present holder counts; existing containers keep the stored target.
        std::fs::remove_file(dir.path().join("mailpit.env")).unwrap();
        files.store(settled(fleet())).unwrap();
        assert_eq!(
            choose_with(&files, Some(fleet()), unopened),
            Ok(Choice::Fleet(fleet()))
        );
        assert_eq!(files.settled(), Some(fleet()));
        assert_eq!(choose_with(&files, None, unopened), Ok(Choice::Nothing));
        assert_eq!(files.current(), Some(fleet()));

        // A holder the node has not seen is opened and tried. The node's target waits for a switch.
        let next = target("10.44.0.21", 1025);
        let mut opened = false;
        let got = choose_with(&files, Some(next), || {
            opened = true;
            Ok(())
        });
        assert_eq!((got, opened), (Ok(Choice::Fleet(next)), true));
        assert_eq!((files.current(), files.settled()), (Some(fleet()), None));
        assert_eq!(files.open(), [fleet(), next]);
    }

    /// Made without a holder, asleep through the switch: the wake gives it both proxies.
    #[test]
    fn an_instance_skipped_and_asleep_at_the_switch_gets_its_proxies_when_it_wakes() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        let mut node = Fake::new(&files, dir.path());
        assert_eq!(choose_with(&files, None, unopened), Ok(Choice::Nothing));
        // Without a holder a wake has nothing to install.
        node.containers[0].asleep = true;
        node.containers[0].wake(&files).unwrap();
        assert_eq!(node.targets(), [None, None]);

        for (guest, foreign) in node.containers.iter_mut().zip([false, true]) {
            (guest.asleep, guest.foreign) = (true, foreign);
        }
        node.up = vec![fleet()];
        assert_eq!(node.switch(fleet(), false)["status"], "switched");
        assert_eq!(node.targets(), [None, None]);
        for guest in &mut node.containers {
            guest.wake(&files).unwrap();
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
        assert_eq!(choose_with(&files, None, unopened), Ok(Choice::Nothing));
        node.containers.push(Box::new("instance-3", None));
        // The observer no longer reports the target, so the Gateway converges app-dev once a holder is back.
        assert_eq!((files.settled(), files.current()), (None, Some(fleet())));
        // Until then a skipped container that wakes stays without a path to a Mailpit that is gone.
        node.containers[2].asleep = true;
        node.containers[2].wake(&files).unwrap();
        assert_eq!(node.containers[2].at, None);

        let out = node.switch(fleet(), false);
        assert_eq!(out["status"], "switched", "{out}");
        assert_eq!(out["containers"], json!(["instance-3"]));
        assert_eq!(files.settled(), Some(fleet()));
    }

    /// A to B with one busy container: the one that moved sleeps and wakes, or boots, before the next converge.
    #[test]
    fn a_container_that_moved_stays_moved_while_another_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        files.store(settled(fleet())).unwrap();
        let next = target("10.44.0.21", 1025);
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![next];
        node.containers[1].busy = true;
        assert_eq!(node.switch(next, false)["status"], "pending");
        assert_eq!(node.targets(), [Some(next), Some(fleet())]);
        assert_eq!(files.current(), Some(fleet()));

        node.containers[0].wake(&files).unwrap();
        assert_eq!(node.containers[0].live, Some(next));
        node.containers[0].boot(&files);
        assert_eq!(node.containers[0].live, Some(next));
        // One that comes from a node with another target takes this node's.
        let mut arrived = Box::new("instance-9", Some(own()));
        arrived.boot(&files);
        assert_eq!(arrived.live, Some(fleet()));

        node.containers[1].busy = false;
        let out = node.switch(next, false);
        assert_eq!(out["containers"], json!(["instance-2"]), "{out}");
        assert_eq!(files.settled(), Some(next));
    }

    /// systemd refuses the reload after the units were written: the running proxies still use the old target, and both
    /// the next wake and the next ordinary converge finish the move.
    #[test]
    fn a_reload_that_failed_on_wake_is_finished_by_the_next_wake_or_converge() {
        for by_converge in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let files = Files::in_folder(dir.path());
            files.store(settled(fleet())).unwrap();
            let mut node = Fake::new(&files, dir.path());
            node.up = vec![fleet()];
            let guest = &mut node.containers[0];
            *guest = Box::new("instance-1", Some(own()));
            guest.reload_fails = true;
            assert!(guest.wake(&files).is_err());
            assert_eq!((guest.at, guest.live), (Some(fleet()), Some(own())));
            // The Gateway no longer sees the node in sync.
            assert_eq!(files.settled(), None);
            if by_converge {
                let out = node.switch(fleet(), false);
                assert_eq!(out["containers"], json!(["instance-1"]), "{out}");
                assert_eq!(files.settled(), Some(fleet()));
            } else {
                assert_eq!(guest.wake(&files), Ok(true));
                assert_eq!(guest.wake(&files), Ok(false), "nothing is left");
            }
            assert_eq!(node.containers[0].live, Some(fleet()));
        }
    }

    /// Frozen through the switch, it wakes while the host is busy: its units cannot be read, or its systemd is late. It
    /// serves visits with the path to the retired Mailpit, so the next ordinary converge has to find it.
    #[test]
    fn a_wake_that_failed_before_its_move_is_repaired_by_an_ordinary_converge() {
        for unreadable in [true, false] {
            let (dir, files) = legacy();
            let mut node = Fake::new(&files, dir.path());
            node.up = vec![own(), fleet()];
            node.containers[0].asleep = true;
            assert_eq!(node.switch(fleet(), false)["status"], "switched");
            assert_eq!(files.own(), None, "the node's own Mailpit is gone");
            node.up = vec![fleet()];

            let guest = &mut node.containers[0];
            (guest.unreadable, guest.slow_boot) = (unreadable, !unreadable);
            assert!(guest.wake(&files).is_err());
            assert_eq!(guest.live, Some(own()));
            assert_eq!(files.settled(), None);

            let out = node.switch(fleet(), false);
            assert_eq!(out["containers"], json!(["instance-1"]), "{out}");
            assert_eq!(node.targets(), [Some(fleet()), Some(fleet())]);
            assert_eq!(files.settled(), Some(fleet()));
        }
        // A node that has not switched has nothing to repair, and records nothing.
        let (_dir, files) = legacy();
        let mut guest = Box::new("instance-1", Some(own()));
        guest.unreadable = true;
        assert!(guest.wake(&files).is_err());
        assert_eq!(files.stored(), Stored::default());
    }

    /// It wakes after the pass skipped it and before the node stored the new target.
    #[test]
    fn a_container_that_wakes_during_the_switch_moves_before_the_own_mailpit_goes() {
        let (dir, files) = legacy();
        let mut node = Fake::new(&files, dir.path());
        node.up = vec![own(), fleet()];
        node.containers[0].asleep = true;
        node.wakes_late = Some(0);
        let out = node.switch(fleet(), false);
        assert_eq!(out["status"], "switched", "{out}");
        assert_eq!(out["containers"], json!(["instance-2", "instance-1"]));
        assert_eq!(node.targets(), [Some(fleet()), Some(fleet())]);
    }

    /// The holder moved and the new one does not greet: a create or a repair on one Instance changes no container and
    /// no node-wide target, and the Instance is told so.
    #[test]
    fn an_unreachable_replacement_changes_neither_the_instance_nor_the_node() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        files.store(settled(fleet())).unwrap();
        let next = target("10.44.0.21", 1025);
        let choice = choose_with(&files, Some(next), || Ok(())).unwrap();
        assert_eq!(choice, Choice::Fleet(next));

        let mut repaired = Box::new("instance-1", Some(fleet()));
        repaired.path = false;
        let error = connect_with(&files, &mut repaired, choice).unwrap_err();
        assert_eq!(error.code(), UNREACHABLE);
        assert_eq!((repaired.at, repaired.live), (Some(fleet()), Some(fleet())));
        assert!(repaired.moves.is_empty());
        let mut made = Box::new("instance-2", None);
        made.path = false;
        let receipt = skip_unreachable(connect_with(&files, &mut made, choice)).unwrap();
        assert_eq!(receipt["status"], "skipped");
        assert_eq!(receipt["reason"], "mail_unreachable");
        assert_eq!(made.at, None);
        assert_eq!((files.current(), files.settled()), (Some(fleet()), None));

        // Once it greets, the Instance uses it and keeps it over a wake; the node follows with its converge.
        repaired.path = true;
        let receipt = connect_with(&files, &mut repaired, choice).unwrap();
        assert_eq!(receipt["status"], "applied");
        repaired.wake(&files).unwrap();
        assert_eq!(repaired.live, Some(next));
        assert_eq!(files.current(), Some(fleet()));

        // A settled holder that stops greeting is not taken on trust either.
        files.store(settled(next)).unwrap();
        repaired.greets = false;
        assert!(connect_with(&files, &mut repaired, choice).is_err());
        assert_eq!(files.settled(), None, "the next converge looks again");
    }

    /// What a visit held during a wake finds: the frozen container's proxies already left the Mailpit that is gone.
    #[test]
    fn a_frozen_container_reaches_the_new_target_before_its_first_visit() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        files.store(settled(fleet())).unwrap();
        let guest = std::cell::RefCell::new(Box::new("instance-1", Some(own())));
        let mut delivered = None;
        super::super::power::release_visits(
            1,
            || guest.borrow_mut().wake(&files),
            || {
                delivered = guest.borrow().live;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(delivered, Some(fleet()));
    }

    /// A container without proxies wakes on, or arrives at, a node that still counts as settled on a holder that is
    /// gone: nothing is installed. One that has proxies keeps them.
    #[test]
    fn a_wake_installs_no_proxies_to_a_holder_that_does_not_greet() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        files.store(settled(fleet())).unwrap();
        let mut kept = Box::new("instance-1", Some(fleet()));
        kept.path = false;
        assert_eq!(kept.wake(&files), Ok(false));
        assert_eq!(kept.live, Some(fleet()));

        let mut bare = Box::new("instance-2", None);
        bare.path = false;
        assert!(bare.wake(&files).is_err());
        assert_eq!((bare.at, bare.moves.len()), (None, 0));
        assert_eq!(files.settled(), None, "the next converge looks again");
    }
}
