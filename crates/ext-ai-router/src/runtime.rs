use std::{future::Future, sync::Arc, time::Duration};

use async_nats::jetstream;
use laravel::{context::Context, crypt::Encrypted};
use laravel_core::context::Internals as _;
use orbit_extension::{Host, HostResult, Refusal, Secret};
use tokio::{
    sync::{Mutex, Notify, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{
    SLUG,
    catalog::{Catalog, Pin, Release},
    collector::{Config, Management},
    snapshot::{self, BUCKET, CATALOG_KEY, KEY, Snapshot, unavailable},
};

// CodexBar rejects snapshots after three minutes. Leave room for collection.
const REFRESH_INTERVAL: Duration = Duration::from_secs(120);

/// One worker per Gateway application.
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
                self.publisher(host)?,
                Arc::clone(&self.refresh),
            )?);
        }
        self.request_refresh();
        Ok(())
    }

    pub(crate) fn publisher(&self, host: &dyn Host) -> HostResult<Publisher> {
        Ok(Publisher {
            js: jetstream::new(host.nats().map_err(|_| unavailable())?),
            writer: Arc::clone(&self.writer),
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
            let relay = orbit_gateway_core::conn_relay::catalog::follow(BUCKET, CATALOG_KEY);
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
                // Let an admitted KV write settle before disable or destroy returns.
                if publisher.refresh(snapshot).await.is_err() {
                    tracing::warn!("AI Router snapshot could not be published");
                }
            }
            Err(error) => tracing::warn!(?error, "AI Router collection failed"),
        }
        interval.reset();
    }
}

// The private snapshot commits the rows, revision, pins and released versions together. Serialize
// refresh, pin and release through publication so a slow fetch cannot overwrite either choice.
pub(crate) struct Publisher {
    js: jetstream::Context,
    writer: Arc<Mutex<()>>,
}

impl Publisher {
    async fn bucket(&self) -> HostResult<jetstream::kv::Store> {
        self.js
            .get_key_value(BUCKET)
            .await
            .map_err(|_| unavailable())
    }

    async fn refresh(&self, mut next: Snapshot) -> HostResult<()> {
        let _guard = self.writer.lock().await;
        let bucket = self.bucket().await?;
        let (previous, released) = snapshot::load(&bucket)
            .await?
            .map_or_default(|s| (s.catalog, s.released));
        next.refresh_catalog(&previous, released)?;
        save(&bucket, &next).await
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
        let bucket = self.bucket().await?;
        let Some(mut current) = snapshot::load(&bucket).await? else {
            // Validate against an empty catalog before the first collection.
            Catalog::default().validate(provider, family, model)?;
            return Ok(None);
        };
        if change(&mut current)? {
            save(&bucket, &current).await?;
        }
        Ok(Some(current))
    }
}

async fn save(bucket: &jetstream::kv::Store, snapshot: &Snapshot) -> HostResult<()> {
    // Watch "catalog" with history for both replay and updates. Compare to the
    // retained value so the next normal collection also repairs a missed publish.
    let catalog = serde_json::to_vec(&snapshot.catalog).map_err(|_| unavailable())?;
    let retained = bucket.get(CATALOG_KEY).await.map_err(|_| unavailable())?;
    let payload = snapshot::encode(snapshot)?;
    bucket
        .put(KEY, payload.into())
        .await
        .map_err(|_| unavailable())?;
    if retained.as_deref() != Some(&catalog)
        && bucket.put(CATALOG_KEY, catalog.into()).await.is_err()
    {
        tracing::warn!("AI Router catalog update could not be published");
    }
    Ok(())
}
