use std::{future::Future, sync::Arc, time::Duration};

use laravel::{context::Context, crypt::Encrypted};
use laravel_core::context::Internals as _;
use orbit_extension::{Host, HostResult, Refusal, Secret};
use orbit_hub_core::{
    AppState,
    conn_relay::catalog::{self as relay, Readiness},
};
use orbit_proto::rpc::ModelCatalog;
use tokio::{
    sync::{Mutex, Notify, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{
    SLUG,
    catalog::{Catalog, Pin, Release},
    collector::{Config, Management},
    snapshot::{self, Snapshot, unavailable},
    store::{self, Document},
};

// CodexBar rejects snapshots after three minutes. Leave room for collection.
const REFRESH_INTERVAL: Duration = Duration::from_secs(120);

/// One worker per Hub application.
#[derive(Default)]
pub(crate) struct Collector {
    worker: Mutex<Option<Worker>>,
    refresh: Arc<Notify>,
    writer: Arc<Mutex<()>>,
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
            *worker = Some(Worker::start(
                config,
                self.publisher().await?,
                Arc::clone(&self.refresh),
            )?);
        }
        self.request_refresh();
        Ok(())
    }

    pub(crate) async fn publisher(&self) -> HostResult<Publisher> {
        let state = laravel::resolve::<AppState>()
            .await
            .map_err(|_| unavailable())?;
        Ok(Publisher {
            writer: Arc::clone(&self.writer),
            catalogs: state.catalog_ready.clone(),
        })
    }

    /// Requests a refresh after a caller has changed an account in `CLIProxyAPI`.
    pub(crate) fn request_refresh(&self) {
        self.refresh.notify_one();
    }

    pub(crate) async fn while_stopped<T>(&self, work: impl Future<Output = T>) -> T {
        let mut worker = self.worker.lock().await;
        stop(&mut worker).await;
        work.await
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
        let catalogs = publisher.catalogs.clone();
        let cancel = CancellationToken::new();
        let (done, finished) = oneshot::channel();
        let stopping = Context::current()
            .ok_or_else(runtime_unavailable)?
            .shutdown();
        let task = collect(
            Arc::clone(&config),
            publisher,
            refresh,
            cancel.clone(),
            stopping,
        );
        laravel::task::background(async move {
            if restore(&catalogs).await.is_err() {
                tracing::warn!(
                    "the stored model catalog could not be read; the next collection brings one"
                );
            }
            let relay = relay::follow();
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
                if publisher.refresh(snapshot).await.is_err() {
                    tracing::warn!("AI Router snapshot could not be published");
                }
            }
            Err(error) => tracing::warn!(?error, "AI Router collection failed"),
        }
        interval.reset();
    }
}

// The private snapshot commits the rows, revision, pins and released versions together with the public catalog. Serialize
// refresh, pin and release, so a slow fetch cannot overwrite either choice.
pub(crate) struct Publisher {
    writer: Arc<Mutex<()>>,
    /// Hands each new catalog to the relay.
    catalogs: Readiness,
}

impl Publisher {
    /// The stored snapshot, and the version a change of it names.
    async fn load() -> HostResult<(Option<Snapshot>, Option<i64>)> {
        let Some(held) = store::document(Document::Snapshot).await? else {
            return Ok((None, None));
        };
        let snapshot = snapshot::decode(held.payload.as_bytes())?;
        Ok((Some(snapshot), Some(held.version)))
    }

    async fn save(&self, snapshot: &Snapshot, expected: Option<i64>) -> HostResult<()> {
        store::save_snapshot(&snapshot::encode(snapshot)?, expected).await?;
        self.catalogs.publish(relayed(&snapshot.catalog)?);
        Ok(())
    }

    async fn refresh(&self, mut next: Snapshot) -> HostResult<()> {
        let _guard = self.writer.lock().await;
        let (held, version) = Self::load().await?;
        let (previous, released) = held.map_or_default(|s| (s.catalog, s.released));
        next.refresh_catalog(&previous, released)?;
        self.save(&next, version).await
    }

    pub(crate) async fn pin(&self, pin: &Pin) -> HostResult<Option<Snapshot>> {
        let model = pin.model.as_deref();
        self.change(&pin.provider, &pin.family, model, |s| s.change_pin(pin))
            .await
    }

    pub(crate) async fn release(&self, release: &Release) -> HostResult<Option<Snapshot>> {
        let model = Some(release.model.as_str());
        self.change(&release.provider, &release.family, model, |s| {
            s.change_release(release)
        })
        .await
    }

    async fn change(
        &self,
        provider: &str,
        family: &str,
        model: Option<&str>,
        change: impl FnOnce(&mut Snapshot) -> HostResult<bool>,
    ) -> HostResult<Option<Snapshot>> {
        let _guard = self.writer.lock().await;
        let (held, version) = Self::load().await?;
        let Some(mut current) = held else {
            // Validate against an empty catalog before the first collection.
            Catalog::default().validate(provider, family, model)?;
            return Ok(None);
        };
        if change(&mut current)? {
            self.save(&current, version).await?;
        }
        Ok(Some(current))
    }
}

/// The catalog as Conn Servers get it.
fn relayed(catalog: &Catalog) -> HostResult<ModelCatalog> {
    let catalog = serde_json::to_value(catalog).map_err(|_| unavailable())?;
    serde_json::from_value(catalog).map_err(|_| unavailable())
}

/// Hands the stored catalog to the relay, which knows none after a restart of the Hub.
async fn restore(catalogs: &Readiness) -> HostResult<()> {
    if let Some(held) = store::document(Document::Catalog).await? {
        catalogs.publish(serde_json::from_str(&held.payload).map_err(|_| unavailable())?);
    }
    Ok(())
}
