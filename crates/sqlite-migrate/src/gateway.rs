use std::{io::SeekFrom, path::Path, time::Duration};

use reqwest::{Client, Method, RequestBuilder, Response, StatusCode, Url, redirect::Policy};
use serde::{Deserialize, Serialize};
use sqlx::{ConnectOptions as _, sqlite::SqliteConnectOptions};
use thiserror::Error;
use tokio::{
    fs::File,
    io::{AsyncSeekExt as _, BufWriter},
};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::{ConversionError, write_postgres_dump};

/// The Orbit database API used to create, import and attach a converted SQLite snapshot.
#[derive(Debug, Clone)]
pub struct Gateway {
    origin: Url,
    client: Client,
}

/// The intended managed database and Instance.
#[derive(Debug, Clone, Copy)]
pub struct Migration<'a> {
    /// An active managed PostgreSQL 18 Database server slug.
    pub server: &'a str,
    /// An unused Orbit database slug.
    pub database: &'a str,
    /// The active, awake Instance that will receive the database under its DB keys.
    pub instance_id: i64,
}

/// The managed Operations started by the migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationOperations {
    /// The database create Operation.
    pub create: Uuid,
    /// The database import Operation.
    pub import: Uuid,
    /// The attachment Operation, if Orbit changed the attachment.
    pub attach: Option<Uuid>,
}

/// A step in the managed database workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stage {
    /// Check the selected PostgreSQL server.
    Server,
    /// Create a managed database.
    Create,
    /// Upload and import the SQL dump.
    Import,
    /// Attach the imported database to the Instance.
    Attach,
}

/// Conversion, admission, or a managed Operation failed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MigrationError {
    /// The configured URL is not an HTTP origin.
    #[error("provide the Gateway's HTTP or HTTPS origin")]
    Origin,
    /// Conversion could not produce a complete dump.
    #[error(transparent)]
    Conversion(#[from] ConversionError),
    /// The requested server is unavailable or uses a different engine or version.
    #[error("choose an active managed PostgreSQL 18 server")]
    Server,
    /// A Gateway request or its response could not be read.
    #[error("{0:?}: could not exchange a response with the Gateway")]
    Transport(Stage, #[source] reqwest::Error),
    /// A Gateway request was refused.
    #[error("{0:?}: Gateway returned HTTP {1}")]
    Http(Stage, StatusCode),
    /// A started Operation did not complete successfully.
    #[error("{0:?}: operation {1} {2}")]
    Operation(Stage, Uuid, &'static str),
}

impl Gateway {
    /// Configure the normal database APIs on a Gateway reached over the Orbit network.
    ///
    /// The URL is the HTTP(S) origin. The Gateway authenticates the client's `WireGuard`
    /// identity. Redirects are disabled so a dump stays on the selected Gateway.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid origin or if the HTTP client cannot be built.
    pub fn new(origin: &str) -> Result<Self, MigrationError> {
        let origin = Url::parse(origin).map_err(|_| MigrationError::Origin)?;
        if !matches!(origin.scheme(), "http" | "https")
            || !origin.has_host()
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
        {
            return Err(MigrationError::Origin);
        }
        laravel_core::tls::install_crypto_provider();
        let client = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|err| MigrationError::Transport(Stage::Server, err))?;
        Ok(Self { origin, client })
    }

    /// Convert a read-only SQLite file, create the database, import the dump and attach it.
    ///
    /// Supply the importer's Operation waiter. It receives the stage and Operation ID
    /// and returns when notified of terminal state
    /// or signals a timeout or event error. The Gateway's Operation record confirms each
    /// success before the next request. Subscribe before calling this method, or have the
    /// waiter account for an Operation that settles before subscription.
    ///
    /// # Errors
    ///
    /// Returns a conversion error before any write, or the failing stage and Operation ID
    /// if one is known. A partial workflow can leave a managed database for inspection.
    pub async fn migrate(
        &self,
        sqlite: &Path,
        target: Migration<'_>,
        wait: impl AsyncFnMut(Stage, Uuid) -> Result<(), ()>,
    ) -> Result<MigrationOperations, MigrationError> {
        let options = SqliteConnectOptions::new()
            .filename(sqlite)
            .read_only(true)
            .pragma("trusted_schema", "OFF");
        let mut source = options.connect().await.map_err(ConversionError::from)?;
        let file = File::from_std(tempfile::tempfile().map_err(ConversionError::from)?);
        let mut dump = BufWriter::new(file);
        write_postgres_dump(&mut source, &mut dump).await?;
        drop(source);
        let mut dump = dump.into_inner();
        dump.seek(SeekFrom::Start(0))
            .await
            .map_err(ConversionError::from)?;
        self.load(dump, target, wait).await
    }

    async fn load(
        &self,
        dump: File,
        target: Migration<'_>,
        mut wait: impl AsyncFnMut(Stage, Uuid) -> Result<(), ()>,
    ) -> Result<MigrationOperations, MigrationError> {
        let server: Server = receive(
            Stage::Server,
            self.request(Method::GET, &["database-servers", target.server]),
        )
        .await?;
        if server.driver != "pgsql" || server.status != "active" || server.tag != "18" {
            return Err(MigrationError::Server);
        }
        let create = self
            .settle(
                Stage::Create,
                send(
                    Stage::Create,
                    self.request(Method::POST, &["database-connections"])
                        .json(&Create {
                            slug: target.database,
                            server: target.server,
                            locale: "C",
                        }),
                )
                .await?,
                &mut wait,
            )
            .await?;
        let import = self
            .settle(
                Stage::Import,
                send(
                    Stage::Import,
                    self.request(
                        Method::POST,
                        &["database-connections", target.database, "import"],
                    )
                    .header(reqwest::header::CONTENT_TYPE, "application/sql")
                    .body(reqwest::Body::wrap_stream(ReaderStream::new(dump))),
                )
                .await?,
                &mut wait,
            )
            .await?;
        let response = send(
            Stage::Attach,
            self.request(
                Method::PUT,
                &[
                    "instances",
                    &target.instance_id.to_string(),
                    "database-connections",
                    target.database,
                ],
            )
            .json(&Attach {
                prefix: "DB",
                replace: true,
            }),
        )
        .await?;
        let attach = if response.status() == StatusCode::OK {
            None
        } else {
            Some(self.settle(Stage::Attach, response, &mut wait).await?)
        };
        Ok(MigrationOperations {
            create,
            import,
            attach,
        })
    }

    fn request(&self, method: Method, path: &[&str]) -> RequestBuilder {
        let mut url = self.origin.clone();
        url.path_segments_mut()
            .expect("an HTTP origin has path segments")
            .clear()
            .extend(["api", "v1"])
            .extend(path);
        self.client.request(method, url)
    }

    async fn settle(
        &self,
        stage: Stage,
        response: Response,
        wait: &mut impl AsyncFnMut(Stage, Uuid) -> Result<(), ()>,
    ) -> Result<Uuid, MigrationError> {
        if response.status() != StatusCode::ACCEPTED {
            return Err(MigrationError::Http(stage, response.status()));
        }
        let start: Operation = decode(stage, response).await?;
        if matches!(start.status, OperationStatus::Running) {
            wait(stage, start.id)
                .await
                .map_err(|()| MigrationError::Operation(stage, start.id, "could not be awaited"))?;
        }
        let finished: Operation = receive(
            stage,
            self.request(Method::GET, &["operations", &start.id.to_string()]),
        )
        .await
        .map_err(|_| MigrationError::Operation(stage, start.id, "could not be confirmed"))?;
        match finished.status {
            OperationStatus::Succeeded if finished.id == start.id => Ok(start.id),
            OperationStatus::Failed => Err(MigrationError::Operation(stage, start.id, "failed")),
            _ => Err(MigrationError::Operation(
                stage,
                start.id,
                "has no confirmed success",
            )),
        }
    }
}

#[derive(Serialize)]
struct Create<'a> {
    slug: &'a str,
    server: &'a str,
    locale: &'static str,
}

#[derive(Serialize)]
struct Attach {
    prefix: &'static str,
    replace: bool,
}

#[derive(Deserialize)]
struct Server {
    driver: String,
    status: String,
    tag: String,
}

#[derive(Deserialize)]
struct Operation {
    id: Uuid,
    status: OperationStatus,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum OperationStatus {
    Running,
    Succeeded,
    Failed,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
}

async fn send(stage: Stage, request: RequestBuilder) -> Result<Response, MigrationError> {
    let response = request
        .send()
        .await
        .map_err(|err| MigrationError::Transport(stage, err.without_url()))?;
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(MigrationError::Http(stage, response.status()))
    }
}

async fn decode<T: serde::de::DeserializeOwned>(
    stage: Stage,
    response: Response,
) -> Result<T, MigrationError> {
    response
        .json::<Envelope<T>>()
        .await
        .map(|envelope| envelope.data)
        .map_err(|err| MigrationError::Transport(stage, err.without_url()))
}

async fn receive<T: serde::de::DeserializeOwned>(
    stage: Stage,
    request: RequestBuilder,
) -> Result<T, MigrationError> {
    decode(stage, send(stage, request).await?).await
}
