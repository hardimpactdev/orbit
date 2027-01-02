use std::{future::Future, sync::Arc, time::Duration};

use laravel::{context::Context, crypt::Encrypted};
use laravel_core::context::Internals as _;
use orbit_extension::{Host, HostResult, Refusal, Secret};
use orbit_proto::rpc::ModelCatalog;
use tokio::{
    sync::{Mutex, Notify, oneshot, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{
    SLUG,
    catalog::{Catalog, Pin, Release},
    collector::{Config, Management},
    snapshot::{Snapshot, unavailable},
    store::{self, Base, Held},
    takeover,
};

// CodexBar rejects snapshots after three minutes. Leave room for collection.
const REFRESH_INTERVAL: Duration = Duration::from_secs(120);

/// How often a change starts over because another process wrote the snapshot meanwhile.
const WRITE_ATTEMPTS: usize = 5;

/// One worker per Hub application.
#[derive(Default)]
pub(crate) struct Collector {
    worker: Mutex<Option<Worker>>,
    refresh: Arc<Notify>,
    publisher: Publisher,
    /// Held while the takeover runs in the background.
    pub(crate) takeover: Arc<Mutex<()>>,
}

impl Collector {
    pub(crate) async fn reconcile(&self, host: &dyn Host) -> HostResult<()> {
        let mut worker = self.worker.lock().await;
        // Re-read under the worker lock so overlapping switches and setup calls converge on
        // the latest committed state even if their post-commit hooks run out of order.
        if !host.extension_enabled(SLUG).await? {
            stop(&mut worker).await;
            return Ok(());
        }
        let Some(config) = load_config(host).await? else {
            stop(&mut worker).await;
            return Ok(());
        };
        if !worker.as_mut().is_some_and(|worker| {
            *worker.config == config
                && matches!(
                    worker.finished.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                )
        }) {
            stop(&mut worker).await;
            if self.publisher.seed(host).await.is_err() {
                tracing::warn!("the stored AI Router catalog could not be read");
            }
            *worker = Some(Worker::start(
                config,
                self.publisher.clone(),
                Arc::clone(&self.refresh),
            )?);
        }
        self.request_refresh();
        Ok(())
    }

    pub(crate) fn publisher(&self) -> &Publisher {
        &self.publisher
    }

    /// The takeover from NATS ended: Conn gets the catalog it brought, and what was collected meanwhile is not lost.
    pub(crate) async fn taken_over(&self, host: &dyn Host) {
        if self.publisher.seed(host).await.is_err() {
            tracing::warn!("the AI Router catalog from NATS could not be read");
        }
        self.request_refresh();
    }

    /// Requests a refresh after a caller has changed an account in `CLIProxyAPI`.
    pub(crate) fn request_refresh(&self) {
        self.refresh.notify_one();
    }

    /// Runs `forget`, which commits the end of the setup and its snapshot, while nothing collects or changes either.
    pub(crate) async fn destroy(
        &self,
        forget: impl Future<Output = HostResult<()>>,
    ) -> HostResult<()> {
        let mut worker = self.worker.lock().await;
        stop(&mut worker).await;
        let _guard = self.publisher.writer.lock().await;
        forget.await?;
        self.publisher.publish(None);
        Ok(())
    }
}

pub(crate) async fn load_config(host: &dyn Host) -> HostResult<Option<Config>> {
    let row = host
        .database()?
        .query("SELECT router_url, management_key FROM ai_router_setups WHERE id = 1")
        .select_one()
        .await
        .map_err(crate::lifecycle::database_error)?;
    row.map(|row| {
        let url = row.try_get(0).map_err(crate::lifecycle::database_error)?;
        let key: Encrypted<String> = row.try_get(1).map_err(crate::lifecycle::database_error)?;
        Ok(Config {
            url,
            management_key: Secret::new(key.into_inner()),
        })
    })
    .transpose()
}

struct Worker {
    config: Arc<Config>,
    cancel: CancellationToken,
    finished: oneshot::Receiver<()>,
}

impl Worker {
    fn start(config: Config, publisher: Publisher, refresh: Arc<Notify>) -> HostResult<Self> {
        let config = Arc::new(config);
        let cancel = CancellationToken::new();
        let (done, finished) = oneshot::channel();
        let stopping = Context::current()
            .ok_or_else(runtime_unavailable)?
            .shutdown();
        let catalogs = publisher.catalogs();
        let task = collect(
            Arc::clone(&config),
            publisher,
            refresh,
            cancel.clone(),
            stopping,
        );
        laravel::task::background(async move {
            let relay = orbit_hub_core::conn_relay::catalog::follow(catalogs);
            tokio::pin!(task);
            tokio::select! {
                () = &mut task => (),
                () = relay => task.await,
            }
            let _ = done.send(());
            Ok(())
        })
        .map_err(|_| runtime_unavailable())?;
        Ok(Self {
            config,
            cancel,
            finished,
        })
    }
}

fn runtime_unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.collector_unavailable",
        "The AI Router collector could not start.",
    )
}

async fn stop(worker: &mut Option<Worker>) {
    if let Some(worker) = worker.as_mut()
        && !worker.finished.is_terminated()
    {
        worker.cancel.cancel();
        let _ = (&mut worker.finished).await;
    }
    *worker = None;
}

async fn collect(
    config: Arc<Config>,
    publisher: Publisher,
    refresh: Arc<Notify>,
    cancel: CancellationToken,
    shutting_down: impl Future<Output = ()>,
) {
    let management = match Management::new(&config) {
        Ok(management) => management,
        Err(error) => {
            tracing::warn!(?error, "AI Router HTTP client could not start");
            return;
        }
    };
    let stopped = async {
        tokio::select! {
            () = cancel.cancelled() => (),
            () = shutting_down => (),
        }
    };
    tokio::pin!(stopped);

    let mut interval =
        tokio::time::interval_at(Instant::now() + REFRESH_INTERVAL, REFRESH_INTERVAL);
    loop {
        tokio::select! {
            biased;
            () = &mut stopped => return,
            () = refresh.notified() => (),
            _ = interval.tick() => (),
        }
        let result = loop {
            tokio::select! {
                biased;
                () = &mut stopped => return,
                // A setup or account change can make the in-flight response stale.
                () = refresh.notified() => (),
                result = management.collect() => break result,
            }
        };
        match result {
            Ok(snapshot) => {
                // Let an admitted write settle before disable or destroy returns.
                let stored = async { publisher.refresh(&*crate::host().await?, snapshot).await };
                if stored.await.is_err() {
                    tracing::warn!("AI Router snapshot could not be published");
                }
            }
            Err(error) => tracing::warn!(?error, "AI Router collection failed"),
        }
        interval.reset();
    }
}

/// Changes the stored snapshot and hands Conn its catalog.
///
/// The snapshot holds the rows, revision, pins and released versions together. Refresh, pin and release each read, change and
/// store it under one lock, so a slow fetch cannot overwrite a choice made meanwhile.
#[derive(Clone)]
pub(crate) struct Publisher {
    writer: Arc<Mutex<()>>,
    catalogs: watch::Sender<Option<ModelCatalog>>,
}

impl Default for Publisher {
    fn default() -> Self {
        Self {
            writer: Arc::default(),
            catalogs: watch::Sender::new(None),
        }
    }
}

impl Publisher {
    /// What Conn gets: the stored catalog, and none before the first collection or after a destroy.
    pub(crate) fn catalogs(&self) -> watch::Receiver<Option<ModelCatalog>> {
        self.catalogs.subscribe()
    }

    /// Hands Conn the stored catalog, and nothing before the takeover.
    pub(crate) async fn seed(&self, host: &dyn Host) -> HostResult<()> {
        let _guard = self.writer.lock().await;
        let Some(Held { base, snapshot }) = store::load(host).await? else {
            return Ok(());
        };
        let Some(mut snapshot) = snapshot else {
            self.publish(None);
            return Ok(());
        };
        // This release can read more or less into the stored rows than the one that stored them. That is another catalog
        // with its own revision, which a destroy has to remember once Conn has it.
        snapshot.catalog.number(base.revision, base.floor)?;
        if snapshot.catalog.revision() > base.floor && !store::save(host, &base, &snapshot).await? {
            return Err(unavailable());
        }
        self.publish(Some(&snapshot.catalog));
        Ok(())
    }

    /// Refuses before the takeover, which asks for another collection when it ends. Never waits for NATS: who stops the
    /// collector waits for this.
    pub(crate) async fn refresh(&self, host: &dyn Host, mut next: Snapshot) -> HostResult<()> {
        let _guard = self.writer.lock().await;
        for _ in 0..WRITE_ATTEMPTS {
            let Held { base, snapshot } = store::load(host).await?.ok_or_else(unavailable)?;
            let (previous, released) = snapshot.map_or_default(|s| (s.catalog, s.released));
            next.refresh_catalog(&previous, released)?;
            if self.save(host, &base, &mut next).await? {
                return Ok(());
            }
        }
        Err(unavailable())
    }

    pub(crate) async fn pin(&self, host: &dyn Host, pin: &Pin) -> HostResult<Option<Snapshot>> {
        let model = pin.model.as_deref();
        self.change(host, &pin.provider, &pin.family, model, |s| {
            s.change_pin(pin)
        })
        .await
    }

    pub(crate) async fn release(
        &self,
        host: &dyn Host,
        release: &Release,
    ) -> HostResult<Option<Snapshot>> {
        let model = Some(release.model.as_str());
        self.change(host, &release.provider, &release.family, model, |s| {
            s.change_release(release)
        })
        .await
    }

    async fn change(
        &self,
        host: &dyn Host,
        provider: &str,
        family: &str,
        model: Option<&str>,
        change: impl Fn(&mut Snapshot) -> HostResult<bool>,
    ) -> HostResult<Option<Snapshot>> {
        takeover::ensure(host).await?;
        let _guard = self.writer.lock().await;
        for _ in 0..WRITE_ATTEMPTS {
            let Held { base, snapshot } = store::load(host).await?.ok_or_else(unavailable)?;
            let Some(mut current) = snapshot else {
                // Validate against an empty catalog before the first collection.
                Catalog::default().validate(provider, family, model)?;
                return Ok(None);
            };
            if !change(&mut current)? || self.save(host, &base, &mut current).await? {
                return Ok(Some(current));
            }
        }
        Err(unavailable())
    }

    /// Stores `next`, made from `base`, then hands Conn its catalog. False if another process wrote first.
    async fn save(&self, host: &dyn Host, base: &Base, next: &mut Snapshot) -> HostResult<bool> {
        next.catalog.number(base.revision, base.floor)?;
        if !store::save(host, base, next).await? {
            return Ok(false);
        }
        self.publish(Some(&next.catalog));
        Ok(true)
    }

    /// Only for the holder of the writer lock, after the commit. An equal catalog is not sent again.
    fn publish(&self, catalog: Option<&Catalog>) {
        let public = catalog.map(|catalog| {
            serde_json::to_value(catalog).and_then(serde_json::from_value::<ModelCatalog>)
        });
        let Ok(next) = public.transpose() else {
            tracing::warn!("invalid public model catalog");
            return;
        };
        self.catalogs.send_if_modified(|held| {
            let changed = *held != next;
            *held = next;
            changed
        });
    }
}
