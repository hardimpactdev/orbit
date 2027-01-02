//! Typed calls to extensions registered by the Hub binary.

use chrono::{DateTime, Utc};
use orbit_extension::{DatabaseCredentialTarget, Registry};
use orbit_hub_shared_operations::{TaskTarget, TaskTargetKind};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, OnceLock};
use tokio::sync::watch;

use crate::access::{Caller, Scope};

static REGISTRY: OnceLock<Registry> = OnceLock::new();
static EMPTY: LazyLock<Registry> = LazyLock::new(Registry::new);

pub fn register(compose: impl FnOnce() -> Registry) -> &'static Registry {
    REGISTRY.get_or_init(compose)
}

pub fn registry() -> &'static Registry {
    REGISTRY.get().unwrap_or(&EMPTY)
}

/// Resolves a node's realtime profile through the enabled extensions that own profile data.
pub async fn realtime_profile(node: &str) -> crate::api::ApiResult<Option<i64>> {
    let enabled = crate::db::extensions::enabled().await?;
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Some(profile) = extension.realtime_profile(node).await? {
            return Ok(Some(profile));
        }
    }
    Ok(None)
}

/// The Orbit panel `panel_id` registered now in the settings `node` shares, through the enabled extensions that own
/// panel registrations. A disabled extension registers nothing.
pub async fn registered_panel(
    node: &str,
    panel_id: &str,
) -> crate::api::ApiResult<Option<orbit_extension::RegisteredPanel>> {
    let enabled = crate::db::extensions::enabled().await?;
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Some(panel) = extension.registered_panel(node, panel_id).await? {
            return Ok(Some(panel));
        }
    }
    Ok(None)
}

/// The tasks that records are about, each with the time of its record, as `caller` may see them: with the identifier and title that
/// the enabled extension gives them, all in one query. Without the Hub access that reading a task needs, none has a name.
/// Neither has one that is gone, also when a later task got its ID.
pub async fn task_targets(
    state: &crate::AppState,
    caller: &Caller,
    records: &[(i64, DateTime<Utc>)],
) -> crate::api::ApiResult<Vec<TaskTarget>> {
    let mut names = HashMap::new();
    if !records.is_empty()
        && crate::access::admit(state, caller, &Scope::Hub)
            .await?
            .is_ok()
    {
        let ids: Vec<i64> = records.iter().map(|(id, _)| *id).collect();
        let enabled = crate::db::extensions::enabled().await?;
        for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
            names.extend(extension.task_names(&ids).await?);
        }
    }
    let target = |(id, at): &(i64, DateTime<Utc>)| {
        let named = names.get(id).filter(|task| task.created_at <= *at);
        TaskTarget {
            kind: TaskTargetKind::Task,
            id: *id,
            name: named.map(|task| task.identifier.clone()),
            title: named.map(|task| task.title.clone()),
        }
    };
    Ok(records.iter().map(target).collect())
}

/// Dispatches database credential invalidations after the SQLite write has committed.
pub async fn database_credentials_changed(targets: &[DatabaseCredentialTarget]) {
    if targets.is_empty() {
        return;
    }
    let enabled = match crate::db::extensions::enabled().await {
        Ok(enabled) => enabled,
        Err(_) => {
            tracing::warn!("could not read enabled extensions for a database credential change");
            return;
        }
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.database_credentials_changed(targets).await {
            tracing::warn!(
                extension = extension.slug(),
                code = error.code,
                "database credential hook failed"
            );
        }
    }
}

/// Run after the host change has committed. Provider failures cannot delay or fail host work.
pub fn firewall_changed(node: String) {
    laravel::task::spawn(async move {
        let Ok(enabled) = crate::db::extensions::enabled().await else {
            tracing::warn!(
                node,
                "could not read enabled extensions after firewall change"
            );
            return;
        };
        for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
            if let Err(error) = extension.firewall_changed(&node).await {
                tracing::warn!(
                    node,
                    extension = extension.slug(),
                    code = error.code,
                    "firewall hook failed"
                );
            }
        }
    });
}

/// Asks each enabled extension whether what it keeps for the firewall of `node` can follow a retirement of `ufw` that brings the
/// waiting `allows` to the node ([`orbit_extension::Extension::ufw_retirement_ready`]).
///
/// # Errors
///
/// The first refusal, or when the switches cannot be read.
pub async fn ufw_retirement_ready(
    node: &str,
    allows: &[i64],
) -> Result<(), orbit_extension::Refusal> {
    let enabled = crate::db::extensions::enabled().await.map_err(|error| {
        tracing::error!(%error, node, "could not read enabled extensions before a retirement of ufw");
        orbit_extension::Refusal::new(500, "internal", "Could not read the enabled extensions.")
    })?;
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        extension.ufw_retirement_ready(node, allows).await?;
    }
    Ok(())
}

/// Has each extension record that `ufw` is retired on `node`, in the caller's transaction
/// ([`orbit_extension::Extension::ufw_retired`]).
///
/// # Errors
///
/// When one of them cannot, so that the caller records nothing either.
pub async fn ufw_retired(node: &str) -> crate::db::Result<()> {
    for extension in registry().iter() {
        extension.ufw_retired(node).await.map_err(|error| {
            laravel::Error::msg(format!(
                "extension {} could not record that ufw is retired: {}",
                extension.slug(),
                error.code
            ))
        })?;
    }
    Ok(())
}

/// Dispatches post-converge hooks without changing the node Operation's outcome.
pub async fn node_converged(node: &str) {
    let enabled = match crate::db::extensions::enabled().await {
        Ok(enabled) => enabled,
        Err(_) => {
            tracing::warn!(
                node,
                "could not read enabled extensions after node convergence"
            );
            return;
        }
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.node_converged(node).await {
            tracing::warn!(
                node,
                extension = extension.slug(),
                code = error.code,
                "node converge hook failed"
            );
        }
    }
}

/// Dispatches cleanup after a node's record is deleted, without changing the removal's outcome.
pub async fn node_removed(node: &str) {
    for extension in registry().iter() {
        if let Err(error) = extension.node_removed(node).await {
            tracing::warn!(
                node,
                extension = extension.slug(),
                code = error.code,
                "node removal hook failed"
            );
        }
    }
}

/// Tells every extension that Instance `id` entered `destroying`, or left it because its destroy failed or was cancelled.
/// The destroy goes on whatever they answer. A cancelled destroy still tells them: nothing else gives back what they ended.
pub async fn instance_removal_changed(id: i64) {
    crate::operations::cancel::settling(async {
        for extension in registry().iter() {
            if let Err(error) = extension.instance_removal_changed(id).await {
                tracing::warn!(
                    instance_id = id,
                    extension = extension.slug(),
                    code = error.code,
                    "Instance removal hook failed"
                );
            }
        }
    })
    .await;
}

/// The admission signals one Hub application spawned that its enabled extensions have not handled yet. Each
/// application's [`crate::AppState`] holds its own, so waiting for one application's signals never waits for another's,
/// such as a parallel test's.
#[derive(Clone)]
pub struct AdmissionSignals(Arc<watch::Sender<usize>>);

impl Default for AdmissionSignals {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(0)))
    }
}

impl AdmissionSignals {
    /// Spawns `signal`, counted until it ends.
    fn spawn(&self, signal: impl Future<Output = ()> + Send + 'static) {
        laravel::task::spawn(counted(self, signal));
    }

    /// Waits until every signal spawned so far has been handled by every enabled extension, including the work an
    /// extension awaits in its hook.
    pub async fn settled(&self) {
        // `wait_for` checks the current count before it waits, so a decrement cannot be missed. `self` holds the
        // sender, so the channel cannot close while this waits.
        let _ = self.0.subscribe().wait_for(|pending| *pending == 0).await;
    }
}

/// One signal counted in [`AdmissionSignals`]. Dropping it uncounts the signal exactly once, so a signal whose task
/// panics, or whose runtime shuts down before the task is polled or finishes, cannot keep the count above zero.
struct PendingSignal(AdmissionSignals);

impl PendingSignal {
    fn start(signals: &AdmissionSignals) -> Self {
        signals.0.send_modify(|pending| *pending += 1);
        Self(signals.clone())
    }
}

impl Drop for PendingSignal {
    fn drop(&mut self) {
        self.0.0.send_modify(|pending| *pending -= 1);
    }
}

/// Counts `signal` in `signals` from now until the returned future finishes or is dropped.
fn counted<F: Future<Output = ()>>(
    signals: &AdmissionSignals,
    signal: F,
) -> impl Future<Output = ()> + use<F> {
    let pending = PendingSignal::start(signals);
    async move {
        let _pending = pending;
        signal.await;
    }
}

/// Spawns `signal`, counted with the current application's admission signals until it ends.
async fn spawn_admission_signal(signal: impl Future<Output = ()> + Send + 'static) {
    match laravel::container::resolve::<crate::AppState>().await {
        Ok(state) => state.admission_signals.spawn(signal),
        Err(_) => tracing::warn!("could not resolve the Hub state to send an admission signal"),
    }
}

/// Sends the typed copy-admission signal for Instance `instance` once the caller's transaction commits (now, outside
/// one). Call it wherever a change to a Project's default may reopen copy admission: its create or deploy ended, its
/// automatic deployment's public tick result changed, or its automatic deployment policy changed. A non-default
/// Instance sends nothing. Extensions recheck admission themselves; the signal never admits a copy.
pub async fn copy_admission_may_reopen(instance: i64) -> crate::db::Result<()> {
    laravel::db::after_commit(move || async move {
        spawn_copy_admission_signal(instance).await;
        Ok(())
    })
    .await
}

/// Spawns the copy-admission signal for Instance `instance` now. Use it only where the change has already committed.
pub async fn spawn_copy_admission_signal(instance: i64) {
    spawn_admission_signal(async move {
        match crate::db::instances::get(instance).await {
            Ok(Some(i)) if i.has_own_seed() => copy_admission_may_have_reopened(i.project_id).await,
            Ok(_) => {}
            Err(_) => tracing::warn!(
                instance,
                "could not read an Instance for its copy-admission signal"
            ),
        }
    })
    .await;
}

/// Tells enabled extensions that copy admission for `project`'s default may have reopened. A hook failure is logged
/// and changes nothing in core.
async fn copy_admission_may_have_reopened(project: i64) {
    let enabled = match crate::db::extensions::enabled().await {
        Ok(enabled) => enabled,
        Err(_) => {
            tracing::warn!(
                project,
                "could not read enabled extensions for a copy-admission signal"
            );
            return;
        }
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.copy_admission_may_have_reopened(project).await {
            tracing::warn!(
                project,
                extension = extension.slug(),
                code = error.code,
                "copy-admission hook failed"
            );
        }
    }
}

/// The task slots of Linux node `node` that no start may take: those its awake copies and incoming transfers hold, and
/// those of wakes, recorded or claimed by an enabled extension that has yet to record them
/// ([`orbit_extension::Extension::claimed_linux_wakes`]). The wake of Instance `except` is left out: one that asks for its
/// own slots does not find them taken by itself. A caller that admits work on the answer reads it in the transaction
/// that records the work, so no other admission comes between.
pub async fn taken_linux_task_slots(node: &str, except: Option<i64>) -> crate::db::Result<usize> {
    let mut claimed = Vec::new();
    for slug in crate::db::extensions::enabled().await? {
        if let Some(extension) = registry().find(&slug) {
            claimed.extend(extension.claimed_linux_wakes(node).await);
        }
    }
    crate::db::instances::taken_linux_task_slots(node, &claimed, except).await
}

/// Whether sleeping Instance `instance` on `node` may not wake for its task yet: it is a Linux task copy, its node limits
/// `task_slots`, and no extension claimed its slots ([`orbit_extension::Extension::claimed_linux_wakes`]). It was awake
/// when its wake was admitted, for example because its sleep still ran, so the wake never asked for them. Read it in the
/// transaction that records the wake.
pub async fn wake_lacks_task_slots(instance: i64, node: &str) -> crate::db::Result<bool> {
    if !crate::db::instances::is_sleeping_linux_task_copy(instance).await?
        || crate::db::get_node(node)
            .await?
            .is_none_or(|node| node.settings.task_slots.is_none())
    {
        return Ok(false);
    }
    for slug in crate::db::extensions::enabled().await? {
        if let Some(extension) = registry().find(&slug)
            && extension
                .claimed_linux_wakes(node)
                .await
                .contains(&instance)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The Linux nodes whose next free task slots a deferred wake waits for, so they take no new task copy
/// ([`orbit_extension::Extension::deferred_linux_wake_nodes`]). They are no usage: [`taken_linux_task_slots`] leaves them
/// out. A caller that places a copy on the answer reads it in the transaction that records the copy.
pub async fn linux_nodes_reserved_for_wakes()
-> crate::db::Result<std::collections::BTreeSet<String>> {
    let mut reserved = std::collections::BTreeSet::new();
    for slug in crate::db::extensions::enabled().await? {
        if let Some(extension) = registry().find(&slug) {
            let nodes = extension.deferred_linux_wake_nodes().await;
            reserved.extend(nodes.map_err(|error| {
                laravel::Error::msg(format!(
                    "extension {slug} could not name the nodes its deferred wakes wait for: {}",
                    error.code
                ))
            })?);
        }
    }
    Ok(reserved)
}

/// Sends the typed VM-capacity signal for macOS node `node` once the caller's transaction commits (now, outside one).
/// Settings and template changes can open capacity for queued starts.
pub async fn vm_capacity_raised(node: &str) -> crate::db::Result<()> {
    let node = node.to_owned();
    laravel::db::after_commit(move || async move {
        spawn_admission_signal(async move { tell_vm_capacity_raised(&node).await }).await;
        Ok(())
    })
    .await
}

/// Tells enabled extensions that `node` may run more task VMs. A hook failure is logged and changes nothing in core.
async fn tell_vm_capacity_raised(node: &str) {
    let Ok(enabled) = crate::db::extensions::enabled().await else {
        tracing::warn!(
            node,
            "could not read enabled extensions for a VM-capacity signal"
        );
        return;
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.vm_capacity_raised(node).await {
            tracing::warn!(
                node,
                extension = extension.slug(),
                code = error.code,
                "VM-capacity hook failed"
            );
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    static LINUX_CAPACITY_SIGNALS: std::sync::Arc<std::sync::atomic::AtomicUsize>;
}

/// Runs `f` and returns how many committed `linux_task_capacity_changed()` signals it emitted on
/// this task, isolated from concurrent tests.
#[cfg(test)]
pub(crate) async fn count_linux_task_capacity_signals<F, T>(f: F) -> (T, usize)
where
    F: std::future::Future<Output = T>,
{
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let out = LINUX_CAPACITY_SIGNALS.scope(counter.clone(), f).await;
    (out, counter.load(std::sync::atomic::Ordering::SeqCst))
}

/// Sends the typed Linux task-capacity signal once the caller's transaction commits (now, outside one). Extensions
/// recheck admission themselves; the signal never admits a copy.
pub async fn linux_task_capacity_changed() -> crate::db::Result<()> {
    #[cfg(test)]
    let counter = LINUX_CAPACITY_SIGNALS.try_with(std::sync::Arc::clone).ok();
    laravel::db::after_commit(move || async move {
        #[cfg(test)]
        if let Some(counter) = counter {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        spawn_linux_task_capacity_signal().await;
        Ok(())
    })
    .await
}

/// Spawns the Linux task-capacity signal now. Use only where the change has already committed or has no SQLite
/// transaction (such as presence coming online).
pub async fn spawn_linux_task_capacity_signal() {
    spawn_admission_signal(tell_linux_task_capacity_changed()).await;
}

/// Spawns the signal that `node`'s agent is back ([`orbit_extension::Extension::node_agent_returned`]). Counted with
/// the other admission signals, so a test that settles those settles this one too.
pub async fn spawn_node_agent_returned(node: String) {
    spawn_admission_signal(async move { tell_node_agent_returned(&node).await }).await;
}

/// Spawns the signal that a live release settled ([`orbit_extension::Extension::deployment_settled`]). Counted with the
/// admission signals, so a test that settles those settles this one too.
pub async fn spawn_deployment_settled(event: orbit_extension::DeploymentSettled) {
    spawn_admission_signal(async move { tell_deployment_settled(&event).await }).await;
}

async fn tell_deployment_settled(event: &orbit_extension::DeploymentSettled) {
    let Ok(enabled) = crate::db::extensions::enabled().await else {
        tracing::warn!(
            release = event.release_id,
            "could not read enabled extensions for a deployment signal"
        );
        return;
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.deployment_settled(event).await {
            tracing::warn!(
                release = event.release_id,
                extension = extension.slug(),
                code = error.code,
                "deployment hook failed"
            );
        }
    }
}

/// Spawns the signal that a deploy or rollback succeeded ([`orbit_extension::Extension::instance_deployed`]). Counted with the
/// admission signals, so a test that settles those settles this one too.
pub async fn spawn_instance_deployed(event: orbit_extension::InstanceDeployed) {
    spawn_admission_signal(async move { tell_instance_deployed(&event).await }).await;
}

async fn tell_instance_deployed(event: &orbit_extension::InstanceDeployed) {
    let Ok(enabled) = crate::db::extensions::enabled().await else {
        tracing::warn!(
            deployment = event.deployment_id,
            "could not read enabled extensions for a deployed Instance"
        );
        return;
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.instance_deployed(event).await {
            tracing::warn!(
                deployment = event.deployment_id,
                extension = extension.slug(),
                code = error.code,
                "hook for a deployed Instance failed"
            );
        }
    }
}

/// Tells enabled extensions that the Conn Servers of `environments` may answer again
/// ([`orbit_extension::Extension::conn_servers_returned`]).
pub(crate) async fn tell_conn_servers_returned(environments: &[String]) {
    let Ok(enabled) = crate::db::extensions::enabled().await else {
        tracing::warn!("could not read enabled extensions for a Conn Server signal");
        return;
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.conn_servers_returned(environments).await {
            tracing::warn!(
                extension = extension.slug(),
                code = error.code,
                "Conn Server hook failed"
            );
        }
    }
}

async fn tell_node_agent_returned(node: &str) {
    let Ok(enabled) = crate::db::extensions::enabled().await else {
        tracing::warn!(
            node,
            "could not read enabled extensions for a node agent signal"
        );
        return;
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.node_agent_returned(node).await {
            tracing::warn!(
                node,
                extension = extension.slug(),
                code = error.code,
                "node agent hook failed"
            );
        }
    }
}

/// Tells enabled extensions that Linux task Instance capacity or eligible node readiness may have reopened. A hook
/// failure is logged and changes nothing in core.
async fn tell_linux_task_capacity_changed() {
    let Ok(enabled) = crate::db::extensions::enabled().await else {
        tracing::warn!("could not read enabled extensions for a Linux task-capacity signal");
        return;
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.linux_task_capacity_changed().await {
            tracing::warn!(
                extension = extension.slug(),
                code = error.code,
                "Linux task-capacity hook failed"
            );
        }
    }
}

/// Reconciles runtime state of enabled extensions after node roles change.
pub async fn reconcile_enabled_runtimes() {
    let enabled = match crate::db::extensions::enabled().await {
        Ok(enabled) => enabled,
        Err(_) => {
            tracing::warn!("could not read enabled extensions for runtime reconciliation");
            return;
        }
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.reconcile_runtime().await {
            tracing::warn!(
                extension = extension.slug(),
                code = error.code,
                "extension runtime could not be reconciled"
            );
        }
    }
}

/// The refusal of a disabled extension's route or MCP tool.
pub fn disabled(slug: &str) -> crate::api::ApiError {
    crate::api::ApiError::conflict(
        "extension.disabled",
        format!("The {slug} extension is disabled."),
    )
}

#[cfg(test)]
mod tests {
    use super::{AdmissionSignals, PendingSignal, counted};
    use std::time::Duration;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    async fn settles(signals: &AdmissionSignals) {
        tokio::time::timeout(Duration::from_secs(5), signals.settled())
            .await
            .expect("signals never settled");
    }

    fn pending(signals: &AdmissionSignals) -> usize {
        *signals.0.borrow()
    }

    #[test]
    fn a_signal_dropped_before_its_first_poll_is_uncounted() {
        let signals = AdmissionSignals::default();
        let rt = runtime();
        rt.spawn(counted(&signals, std::future::pending()));
        assert_eq!(pending(&signals), 1);
        drop(rt);
        assert_eq!(pending(&signals), 0);
        runtime().block_on(settles(&signals));
    }

    #[test]
    fn a_signal_still_running_when_its_runtime_shuts_down_is_uncounted() {
        let signals = AdmissionSignals::default();
        let rt = runtime();
        let (polled, started) = tokio::sync::oneshot::channel();
        rt.block_on(async {
            tokio::spawn(counted(&signals, async move {
                let _ = polled.send(());
                std::future::pending::<()>().await;
            }));
            started.await.unwrap();
        });
        assert_eq!(pending(&signals), 1);
        drop(rt);
        runtime().block_on(settles(&signals));
    }

    #[test]
    fn a_panicking_signal_is_uncounted() {
        let signals = AdmissionSignals::default();
        runtime().block_on(async {
            let task = tokio::spawn(counted(&signals, async { panic!("signal hook panicked") }));
            assert!(task.await.unwrap_err().is_panic());
            settles(&signals).await;
        });
    }

    #[test]
    fn settling_waits_for_every_pending_signal() {
        let signals = AdmissionSignals::default();
        runtime().block_on(async {
            let first = PendingSignal::start(&signals);
            let second = PendingSignal::start(&signals);
            let settled = tokio::spawn({
                let signals = signals.clone();
                async move { signals.settled().await }
            });
            drop(first);
            tokio::task::yield_now().await;
            assert!(!settled.is_finished());
            drop(second);
            tokio::time::timeout(Duration::from_secs(5), settled)
                .await
                .expect("signals never settled")
                .unwrap();
        });
    }

    #[test]
    fn settling_one_applications_signals_never_waits_for_anothers() {
        let busy = AdmissionSignals::default();
        let idle = AdmissionSignals::default();
        runtime().block_on(async {
            let (finish, finished) = tokio::sync::oneshot::channel::<()>();
            let signal = tokio::spawn(counted(&busy, async move {
                let _ = finished.await;
            }));
            settles(&idle).await;

            let settled = tokio::spawn({
                let busy = busy.clone();
                async move { busy.settled().await }
            });
            tokio::task::yield_now().await;
            assert!(!settled.is_finished());
            finish.send(()).unwrap();
            signal.await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), settled)
                .await
                .expect("signals never settled")
                .unwrap();
        });
    }
}
