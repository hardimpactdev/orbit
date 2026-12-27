//! Embedded `laravel-rust` application backed by `<state-dir>/app.sqlite`.
//!
//! Keeps application CRUD, Eloquent models, encryption keys, and migrations separate from
//! `engine.sqlite` and from `conn-server`'s HTTP/CLI wiring.

use std::{
    any::{Any, TypeId},
    collections::HashMap,
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use laravel::{
    Application,
    config::{
        Env,
        database::{ConnectionConfig, SqliteJournalMode, SqliteOptions, SqliteSynchronous},
    },
    crypt::{Cipher, Encrypter},
    db::DatabaseManager,
    http::middleware::{
        ConvertEmptyStringsToNull, HandleCors, SecurityHeaders, SpoofMethods, TrimStrings,
        TrustHosts,
    },
    testing::MakesConsoleRequests as _,
};

pub mod models;

/// Persistent `APP_KEY` file in the server state directory (`0600`).
pub const APP_KEY_FILE: &str = "laravel-app.key";

/// Prefix for temporary key files staged before atomic publication.
pub const APP_KEY_TMP_PREFIX: &str = "laravel-app.key.tmp-";

/// Conn-specific environment variable for overriding the embedded Laravel `APP_KEY`.
pub const APP_KEY_ENV: &str = "CONN_LARAVEL_APP_KEY";

/// Conn-specific environment variable for previous embedded Laravel encryption keys.
pub const APP_PREVIOUS_KEYS_ENV: &str = "CONN_LARAVEL_APP_PREVIOUS_KEYS";

/// Legacy unprefixed environment variable ignored since PR #597 (inspected only for upgrade
/// diagnostics; never trusted as an encryption key so unrelated Laravel shells cannot hijack Conn).
pub const LEGACY_APP_KEY_ENV: &str = "APP_KEY";

/// Legacy unprefixed previous-keys environment variable ignored since PR #597.
pub const LEGACY_APP_PREVIOUS_KEYS_ENV: &str = "APP_PREVIOUS_KEYS";

/// Dedicated SQLite database for `laravel-rust` models and tables.
pub const APP_DB_FILE: &str = "app.sqlite";

/// Advisory lock file serializing `migrate --force` across daemon and CLI processes (`0600`).
pub const MIGRATE_LOCK_FILE: &str = "app.sqlite.migrate.lock";

/// `APP_BASE_PATH` for an application without a state directory. Laravel reads `lang/*.json` under
/// the base path when it builds any application, and its default is the working directory, which may
/// be a user's project. Nothing can exist under a device file, so Laravel finds no files there.
pub const NO_BASE_PATH: &str = "/dev/null";

/// Optional callback that registers Laravel container services during boot.
pub type ServiceConfigurator = Box<dyn FnOnce(&mut laravel::container::Registrar) + Send>;

/// Optional callback that registers Laravel routes during boot.
pub type RouteConfigurator = Box<dyn FnOnce(&mut laravel::routing::Routing) + Send>;

/// Optional callback that registers Laravel console commands for CLI applications.
pub type CommandConfigurator = Box<dyn FnOnce(&mut laravel::console::Commands) + Send>;

/// Optional callback invoked at the start of [`AppHandle::shutdown`] before closing the SQLite pool.
pub type ShutdownHook = Arc<dyn Fn() + Send + Sync>;

/// Configuration options for [`AppHandle::boot_configured`].
#[derive(Default)]
pub struct BootOptions {
    pub app_key_override: Option<String>,
    pub app_previous_keys_override: Option<String>,
    pub configure_services: Option<ServiceConfigurator>,
    pub configure_routing: Option<RouteConfigurator>,
    pub on_shutdown: Option<ShutdownHook>,
    /// Crate name passed to `registrar.discover(...)`.
    pub discover_crate: Option<&'static str>,
    /// Handler prefix included when scanning [`AppHandle::extra_routes`].
    pub extra_route_prefix: Option<&'static str>,
    /// Built-in handler prefix excluded from [`AppHandle::extra_routes`].
    pub builtin_route_prefix: Option<&'static str>,
    /// Whether to inspect `extra_routes` after building the application.
    pub collect_extra_routes: bool,
    extensions: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
}

impl fmt::Debug for BootOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BootOptions")
            .field("has_app_key_override", &self.app_key_override.is_some())
            .field(
                "has_app_previous_keys_override",
                &self.app_previous_keys_override.is_some(),
            )
            .field("discover_crate", &self.discover_crate)
            .field("collect_extra_routes", &self.collect_extra_routes)
            .finish_non_exhaustive()
    }
}

impl BootOptions {
    /// Attaches an immutable extension value retrievable via [`AppHandle::extension`].
    pub fn with_extension<T: Clone + Send + Sync + 'static>(mut self, value: T) -> Self {
        self.extensions.insert(TypeId::of::<T>(), Box::new(value));
        self
    }
}

/// Errors returned while booting or migrating the embedded Laravel application.
#[derive(Debug, thiserror::Error)]
pub enum LaravelAppError {
    #[error("cannot prepare state directory or APP_KEY file: {0}")]
    Io(#[from] io::Error),
    #[error("invalid Laravel encryption key: {0}")]
    InvalidKey(String),
    #[error(
        "refusing to generate a new {key_path} because {db_path} already contains encrypted records; restore the original laravel-app.key or set {APP_KEY_ENV}{legacy_hint}"
    )]
    MissingKeyForEncryptedDb {
        key_path: String,
        db_path: String,
        legacy_hint: String,
    },
    #[error("background task failed while preparing Laravel state: {0}")]
    Join(String),
    #[error("cannot configure Laravel application: {0}")]
    Startup(#[from] laravel::foundation::StartupError),
    #[error("cannot boot Laravel application: {0}")]
    Boot(String),
    #[error("Laravel migrations failed (exit {code}): {output}")]
    Migrate { code: u8, output: String },
}

/// Clonable handle to the booted `laravel-rust` [`Application`].
#[derive(Clone)]
pub struct AppHandle {
    app: Application,
    db_path: PathBuf,
    key_path: PathBuf,
    extensions: Arc<HashMap<TypeId, Box<dyn Any + Send + Sync>>>,
    on_shutdown: Option<ShutdownHook>,
    /// Additional route URIs registered through a custom routing callback (empty in production).
    extra_routes: Arc<[String]>,
    /// Test-only: route DB operations through an unpaused helper runtime so
    /// `#[tokio::test(start_paused = true)]` tests do not trip `laravel-rust`'s SQLite pool
    /// `connect`/`acquire` timeouts or connection-parking sweep timer.
    #[cfg(any(test, feature = "test-util"))]
    use_test_runtime: bool,
}

impl fmt::Debug for AppHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppHandle")
            .field("db_path", &self.db_path)
            .field("key_path", &self.key_path)
            .field("extra_routes", &self.extra_routes)
            .finish_non_exhaustive()
    }
}

/// Puts back the empty columns and the table that `2026_12_21_000012_drop_t3_auth` drops, as its
/// statements name them, and forgets that it ran, so the next boot runs it again. Answers the
/// column that marks the sessions it deletes.
#[cfg(any(test, feature = "test-util"))]
pub fn undo_auth_drop(db: &rusqlite::Connection) -> rusqlite::Result<String> {
    let source = include_str!("../database/migrations/2026_12_21_000012_drop_t3_auth.rs");
    let mut marked = String::new();
    for sql in source.split('"') {
        if let Some((table, column)) = sql.split_once(" DROP COLUMN ") {
            db.execute_batch(&format!("{table} ADD COLUMN {column} BOOLEAN DEFAULT 0"))?;
        } else if let Some(table) = sql.strip_prefix("DROP TABLE ") {
            db.execute_batch(&format!("CREATE TABLE {table} (id TEXT PRIMARY KEY)"))?;
        } else if let Some(rule) = sql.strip_prefix("DELETE FROM auth_sessions WHERE ") {
            marked = rule.trim_end_matches(" = 1").to_owned();
        }
    }
    db.execute_batch("DELETE FROM migrations WHERE migration = '2026_12_21_000012_drop_t3_auth'")?;
    Ok(marked)
}

#[cfg(any(test, feature = "test-util"))]
fn paused_test_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::LazyLock<tokio::runtime::Runtime> = std::sync::LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build test DB runtime")
    });
    &RUNTIME
}

#[cfg(any(test, feature = "test-util"))]
fn run_on_test_runtime<T: Send>(future: impl std::future::Future<Output = T> + Send) -> T {
    std::thread::scope(|scope| {
        scope
            .spawn(|| paused_test_runtime().block_on(future))
            .join()
            .expect("test DB runtime thread")
    })
}

impl AppHandle {
    /// Boots the embedded Laravel application for `state_dir`, persisting `APP_KEY` at
    /// `<state-dir>/laravel-app.key` (unless `CONN_LARAVEL_APP_KEY` is set in the process
    /// environment), forwarding `CONN_LARAVEL_APP_PREVIOUS_KEYS` when present, opening
    /// `<state-dir>/app.sqlite`, and running pending migrations programmatically.
    pub async fn boot(state_dir: &Path) -> Result<Self, LaravelAppError> {
        Self::boot_with_options_and_legacy_hint(
            state_dir,
            BootOptions {
                app_key_override: std::env::var(APP_KEY_ENV).ok(),
                app_previous_keys_override: std::env::var(APP_PREVIOUS_KEYS_ENV).ok(),
                ..BootOptions::default()
            },
            has_nonempty_env(LEGACY_APP_KEY_ENV),
        )
        .await
    }

    /// Boots the embedded Laravel application with caller-supplied [`BootOptions`] (reading
    /// `CONN_LARAVEL_APP_KEY` / `CONN_LARAVEL_APP_PREVIOUS_KEYS` from the environment only when
    /// not overridden in `options`).
    pub async fn boot_configured(
        state_dir: &Path,
        mut options: BootOptions,
    ) -> Result<Self, LaravelAppError> {
        let env_lookup = options.app_key_override.is_none();
        if env_lookup {
            options.app_key_override = std::env::var(APP_KEY_ENV).ok();
        }
        if options.app_previous_keys_override.is_none() && env_lookup {
            options.app_previous_keys_override = std::env::var(APP_PREVIOUS_KEYS_ENV).ok();
        }
        Self::boot_with_options_and_legacy_hint(
            state_dir,
            options,
            env_lookup && has_nonempty_env(LEGACY_APP_KEY_ENV),
        )
        .await
    }

    /// Boots the embedded Laravel application with explicit [`BootOptions`] without reading
    /// process environment variables (used by tests and explicit overrides).
    pub async fn boot_explicit(
        state_dir: &Path,
        options: BootOptions,
    ) -> Result<Self, LaravelAppError> {
        Self::boot_with_options_and_legacy_hint(state_dir, options, false).await
    }

    /// Boots the embedded Laravel application with an explicit `APP_KEY` override and optional
    /// routing callback without mutating process environment variables.
    pub async fn boot_with_options(
        state_dir: &Path,
        app_key_override: Option<String>,
        configure_routing: Option<RouteConfigurator>,
    ) -> Result<Self, LaravelAppError> {
        let collect_extra_routes = configure_routing.is_some();
        Self::boot_with_options_and_legacy_hint(
            state_dir,
            BootOptions {
                app_key_override,
                configure_routing,
                collect_extra_routes,
                ..BootOptions::default()
            },
            false,
        )
        .await
    }

    /// Boots the embedded Laravel application with explicit `APP_KEY` and `APP_PREVIOUS_KEYS`
    /// overrides and an optional routing callback.
    pub async fn boot_with_keys(
        state_dir: &Path,
        app_key_override: Option<String>,
        app_previous_keys_override: Option<String>,
        configure_routing: Option<RouteConfigurator>,
    ) -> Result<Self, LaravelAppError> {
        let collect_extra_routes = configure_routing.is_some();
        Self::boot_with_options_and_legacy_hint(
            state_dir,
            BootOptions {
                app_key_override,
                app_previous_keys_override,
                configure_routing,
                collect_extra_routes,
                ..BootOptions::default()
            },
            false,
        )
        .await
    }

    async fn boot_with_options_and_legacy_hint(
        state_dir: &Path,
        options: BootOptions,
        legacy_app_key_set: bool,
    ) -> Result<Self, LaravelAppError> {
        let BootOptions {
            app_key_override,
            app_previous_keys_override,
            configure_services,
            configure_routing,
            on_shutdown,
            discover_crate,
            extra_route_prefix,
            builtin_route_prefix,
            collect_extra_routes,
            extensions,
        } = options;

        let state_dir_owned = state_dir.to_path_buf();
        let (app_key, key_path, db_path) = tokio::task::spawn_blocking(move || {
            let (app_key, key_path) = load_or_create_app_key_with_legacy_hint(
                &state_dir_owned,
                app_key_override.as_deref(),
                legacy_app_key_set,
            )?;
            let db_path = state_dir_owned.join(APP_DB_FILE);
            ensure_private_sqlite_file(&db_path)?;
            Ok::<_, LaravelAppError>((app_key, key_path, db_path))
        })
        .await
        .map_err(|error| LaravelAppError::Join(error.to_string()))??;

        let validated_previous_keys =
            validate_previous_keys(app_previous_keys_override.as_deref())?;

        let app = build_application(
            state_dir,
            &db_path,
            app_key,
            validated_previous_keys,
            discover_crate,
            configure_services,
            configure_routing,
        )?;
        let extra_routes: Arc<[String]> = if collect_extra_routes {
            app.routes()
                .iter()
                .filter(|route| {
                    let matches_prefix =
                        extra_route_prefix.is_none_or(|prefix| route.handler.starts_with(prefix));
                    let is_builtin = builtin_route_prefix
                        .is_some_and(|prefix| route.handler.starts_with(prefix));
                    matches_prefix && !is_builtin
                })
                .map(|route| route.uri.clone())
                .collect::<Vec<_>>()
                .into()
        } else {
            Arc::from([])
        };
        app.boot()
            .await
            .map_err(|error| LaravelAppError::Boot(format!("{error:#}")))?;
        app.encrypter()
            .map_err(|error| LaravelAppError::InvalidKey(error.to_string()))?;

        let state_dir_for_lock = state_dir.to_path_buf();
        let _migrate_lock = tokio::task::spawn_blocking(move || {
            let lock = acquire_migration_lock(&state_dir_for_lock)?;
            sweep_abandoned_key_tmp_files(&state_dir_for_lock);
            Ok::<_, io::Error>(lock)
        })
        .await
        .map_err(|error| LaravelAppError::Join(error.to_string()))??;
        let migrate = app.command("migrate --force").await;
        drop(_migrate_lock);
        if migrate.exit_code() != 0 {
            let output = format!("{}{}", migrate.output(), migrate.error_output());
            return Err(LaravelAppError::Migrate {
                code: migrate.exit_code(),
                output: output.trim().to_owned(),
            });
        }

        let db_path_for_perms = db_path.clone();
        tokio::task::spawn_blocking(move || tighten_sqlite_sidecar_permissions(&db_path_for_perms))
            .await
            .map_err(|error| LaravelAppError::Join(error.to_string()))??;

        Ok(Self {
            app,
            db_path,
            key_path,
            extensions: Arc::new(extensions),
            on_shutdown,
            extra_routes,
            #[cfg(any(test, feature = "test-util"))]
            use_test_runtime: false,
        })
    }

    /// Boots `AppHandle` on an isolated unpaused runtime for tests that run with
    /// `#[tokio::test(start_paused = true)]`.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn boot_for_paused_test(state_dir: &Path) -> Result<Self, LaravelAppError> {
        let dir = state_dir.to_path_buf();
        let mut handle =
            run_on_test_runtime(async move { Self::boot_with_options(&dir, None, None).await })?;
        handle.use_test_runtime = true;
        Ok(handle)
    }

    /// Runs async work inside the Laravel application context so `laravel::db`, models,
    /// `laravel::crypt`, and `laravel::resolve` work cleanly from RPC methods and background tasks.
    #[cfg(not(any(test, feature = "test-util")))]
    pub async fn scope<T>(&self, callback: impl AsyncFnOnce() -> T) -> T {
        self.app.scope(callback).await
    }

    /// Runs async work inside the Laravel application context so `laravel::db`, models,
    /// `laravel::crypt`, and `laravel::resolve` work cleanly from RPC methods and background tasks.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn scope<T: Send, Fut, F>(&self, callback: F) -> T
    where
        F: FnOnce() -> Fut + Send,
        Fut: std::future::Future<Output = T> + Send,
    {
        if self.use_test_runtime {
            return run_on_test_runtime(self.app.scope(async move || callback().await));
        }
        self.app.scope(async move || callback().await).await
    }

    /// Looks up an immutable extension attached at boot via [`BootOptions::with_extension`].
    pub fn extension<T: Clone + Send + Sync + 'static>(&self) -> Option<T> {
        self.extensions
            .get(&TypeId::of::<T>())
            .and_then(|value| value.downcast_ref::<T>())
            .cloned()
    }

    /// Returns a cloned Axum router for the Laravel application.
    pub fn router(&self) -> axum::Router {
        self.app.clone().into_router()
    }

    /// Returns any extra route URIs registered through a custom routing callback.
    pub fn extra_routes(&self) -> Arc<[String]> {
        Arc::clone(&self.extra_routes)
    }

    /// Returns the underlying [`Application`].
    pub const fn app(&self) -> &Application {
        &self.app
    }

    /// Returns the `<state-dir>/app.sqlite` path.
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Returns the `<state-dir>/laravel-app.key` path.
    pub fn key_path(&self) -> &Path {
        &self.key_path
    }

    /// Runs a non-blocking SQLite WAL checkpoint (`PRAGMA wal_checkpoint(PASSIVE)`) and verifies
    /// that all WAL frames were flushed into `<state-dir>/app.sqlite` (`busy == 0 && log >= 0 &&
    /// checkpointed == log`), followed by `sync_all()` on the database file.
    ///
    /// Returns `Ok(true)` only when the durability boundary is verified (safe to unlink a retired
    /// legacy source file), or `Ok(false)` when an active reader prevented a full checkpoint
    /// (caller must retain the legacy file for retry on a later boot).
    pub async fn durable_checkpoint(&self) -> Result<bool, LaravelAppError> {
        let checkpointed = self
            .scope(async || -> laravel::Result<bool> {
                let rows = laravel::db::query!("PRAGMA wal_checkpoint(PASSIVE)")
                    .select()
                    .await?;
                let Some(row) = rows.first() else {
                    return Ok(false);
                };
                let busy: i64 = row.try_get("busy")?;
                let log: i64 = row.try_get("log")?;
                let checkpointed: i64 = row.try_get("checkpointed")?;
                Ok(busy == 0 && log >= 0 && checkpointed == log)
            })
            .await
            .map_err(|error| LaravelAppError::Boot(format!("wal checkpoint failed: {error:#}")))?;
        if checkpointed {
            let db_path = self.db_path.clone();
            tokio::task::spawn_blocking(move || {
                fs::File::open(&db_path)?.sync_all()?;
                Ok::<(), io::Error>(())
            })
            .await
            .map_err(|error| LaravelAppError::Join(error.to_string()))??;
        }
        Ok(checkpointed)
    }

    /// Gracefully invokes any shutdown hook and closes the `app.sqlite` database pool.
    pub async fn shutdown(&self) {
        if let Some(hook) = &self.on_shutdown {
            hook();
        }
        #[cfg(any(test, feature = "test-util"))]
        if self.use_test_runtime {
            run_on_test_runtime(async {
                let manager = self.app.resolve::<DatabaseManager>().await;
                let _ = tokio::time::timeout(Duration::from_secs(5), manager.shutdown()).await;
            });
            return;
        }
        let manager = self.app.resolve::<DatabaseManager>().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), manager.shutdown()).await;
    }
}

/// Builds a lightweight synchronous Laravel router with Conn's standard middleware overrides for
/// unit tests that mount Laravel routes without booting a full [`AppHandle`].
pub fn build_ephemeral_router(
    configure_services: ServiceConfigurator,
    configure_routing: RouteConfigurator,
) -> Result<axum::Router, LaravelAppError> {
    let env = Env::from_iter([
        ("APP_NAME", "conn-server".to_owned()),
        ("APP_ENV", "testing".to_owned()),
        ("APP_DEBUG", "false".to_owned()),
        ("APP_KEY", Encrypter::generate_key(Cipher::Aes256Cbc)),
        ("APP_BASE_PATH", NO_BASE_PATH.to_owned()),
        ("CACHE_STORE", "memory".to_owned()),
        ("SESSION_DRIVER", "memory".to_owned()),
        ("QUEUE_CONNECTION", "sync".to_owned()),
        ("BROADCAST_CONNECTION", "discard".to_owned()),
        ("MAIL_MAILER", "log".to_owned()),
        ("SMS_SENDER", "log".to_owned()),
        ("FEATURE_STORE", "memory".to_owned()),
        ("WORKFLOW_STORE", "memory".to_owned()),
    ]);

    let app = Application::configure()
        .replace_env(env)
        .with_services(move |registrar| {
            configure_services(registrar);
        })
        .with_middleware(|middleware, _| {
            middleware.remove::<TrustHosts>();
            middleware.trust_proxies(["*"]);
            middleware.remove::<TrimStrings>();
            middleware.remove::<ConvertEmptyStringsToNull>();
            middleware.remove::<SpoofMethods>();
            middleware.remove::<HandleCors>();
            middleware.remove::<SecurityHeaders>();
        })
        .with_routing(move |routing, _| {
            configure_routing(routing);
        })
        .try_create()?;
    Ok(app.into_router())
}

fn sqlite_connection_config(db_path: &Path) -> ConnectionConfig {
    let sqlite_options = SqliteOptions::new()
        .filename(db_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);
    let mut connection = ConnectionConfig::sqlite(sqlite_options)
        .initialize("PRAGMA cache_size = -256")
        .initialize("PRAGMA mmap_size = 0");
    connection.max_connections = 4;
    connection
}

/// Builds the `laravel::Application` synchronously so the non-`Send` `ApplicationBuilder` is
/// never held across an `.await` point.
fn build_application(
    state_dir: &Path,
    db_path: &Path,
    app_key: String,
    app_previous_keys: Option<String>,
    discover_crate: Option<&'static str>,
    configure_services: Option<ServiceConfigurator>,
    configure_routing: Option<RouteConfigurator>,
) -> Result<Application, LaravelAppError> {
    let connection = sqlite_connection_config(db_path);

    // Isolate the embedded Laravel app from any `.env` file in the server's working
    // directory (which may belong to a user's project).
    let mut env_entries = vec![
        ("APP_NAME", "conn-server".to_owned()),
        ("APP_ENV", "production".to_owned()),
        ("APP_DEBUG", "false".to_owned()),
        ("APP_KEY", app_key),
        ("APP_BASE_PATH", state_dir.to_string_lossy().into_owned()),
        ("DB_CONNECTION", "sqlite".to_owned()),
        ("CACHE_STORE", "memory".to_owned()),
        ("SESSION_DRIVER", "memory".to_owned()),
        ("QUEUE_CONNECTION", "sync".to_owned()),
        ("BROADCAST_CONNECTION", "discard".to_owned()),
        ("MAIL_MAILER", "log".to_owned()),
        ("SMS_SENDER", "log".to_owned()),
        ("FEATURE_STORE", "memory".to_owned()),
        ("WORKFLOW_STORE", "memory".to_owned()),
    ];
    if let Some(previous_keys) = app_previous_keys
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        env_entries.push(("APP_PREVIOUS_KEYS", previous_keys.to_owned()));
    }
    let env = Env::from_iter(env_entries);

    let builder = Application::configure()
        .replace_env(env)
        .with_config(move |config, _| {
            config.database.default = "sqlite".to_owned();
            config.database.add_connection("sqlite", connection);
        })
        .with_services(move |registrar| {
            if let Some(services_fn) = configure_services {
                services_fn(registrar);
            }
            if let Some(crate_name) = discover_crate {
                registrar.discover(crate_name);
            }
        })
        .with_migrations(app_migrations())
        .with_middleware(|middleware, _| {
            // Conn listens on loopback ephemeral ports, Tailscale IPs, LAN IPs, and Orbit proxy
            // hosts; TrustHosts would reject those Host headers with 400 Bad Request.
            middleware.remove::<TrustHosts>();
            middleware.trust_proxies(["*"]);
            middleware.remove::<TrimStrings>();
            middleware.remove::<ConvertEmptyStringsToNull>();
            middleware.remove::<SpoofMethods>();
            middleware.remove::<HandleCors>();
            middleware.remove::<SecurityHeaders>();
        })
        .with_routing(move |routing, _| {
            if let Some(routing_fn) = configure_routing {
                routing_fn(routing);
            }
        });

    Ok(builder.try_create()?)
}

/// Exclusive advisory lock guard serializing `migrate --force` on `<state-dir>/app.sqlite`.
#[derive(Debug)]
pub struct MigrationLockGuard(
    #[expect(
        dead_code,
        reason = "holds the OS file descriptor open for the duration of the flock"
    )]
    fs::File,
);

/// Acquires an exclusive `flock` advisory lock on `<state-dir>/app.sqlite.migrate.lock` (`0600`).
pub fn acquire_migration_lock(state_dir: &Path) -> io::Result<MigrationLockGuard> {
    fs::create_dir_all(state_dir)?;
    let lock_path = state_dir.join(MIGRATE_LOCK_FILE);
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(&lock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
            .map_err(io::Error::from)?;
    }
    Ok(MigrationLockGuard(file))
}

/// Validates that `raw` is a 32-byte AES-256 Laravel key using Laravel's own strict
/// [`Encrypter::new`] parser (canonical standard base64 with zero trailing bits, or 32 raw bytes).
pub fn validate_aes256_app_key(raw: &str) -> Result<String, LaravelAppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LaravelAppError::InvalidKey(
            "key must not be empty".to_owned(),
        ));
    }
    Encrypter::new(trimmed, Cipher::Aes256Cbc).map_err(|error| {
        LaravelAppError::InvalidKey(format!("{error} (expected a 32-byte AES-256 key)"))
    })?;
    Ok(trimmed.to_owned())
}

fn validate_previous_keys(raw: Option<&str>) -> Result<Option<String>, LaravelAppError> {
    let Some(value) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let mut validated = Vec::new();
    for part in value.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        validated.push(validate_aes256_app_key(trimmed)?);
    }
    if validated.is_empty() {
        Ok(None)
    } else {
        Ok(Some(validated.join(",")))
    }
}

/// Sweeps any abandoned `laravel-app.key.tmp-*` (or legacy `laravel-app.key.*.tmp`) files left
/// behind in `state_dir` by a crashed process. Must be called while holding `acquire_migration_lock`.
fn sweep_abandoned_key_tmp_files(state_dir: &Path) {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_tmp = name.starts_with(APP_KEY_TMP_PREFIX)
            || (name.starts_with("laravel-app.key.") && name.ends_with(".tmp"));
        if is_tmp {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Returns `true` if `<state-dir>/app.sqlite` already exists on disk and contains any rows
/// encrypted with `APP_KEY` (`scheduled_tasks.webhook_secret`, `test_logins`, `secret_requests`,
/// or `secrets`).
fn db_has_encrypted_rows(db_path: &Path) -> io::Result<bool> {
    if !db_path.try_exists()? {
        return Ok(false);
    }
    if fs::metadata(db_path)?.len() == 0 {
        return Ok(false);
    }
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| {
        io::Error::other(format!(
            "open {} to check encrypted rows: {error}",
            db_path.display()
        ))
    })?;

    let checks = [
        (
            "scheduled_tasks",
            "SELECT 1 FROM scheduled_tasks WHERE webhook_secret IS NOT NULL AND TRIM(webhook_secret) != '' LIMIT 1",
        ),
        ("test_logins", "SELECT 1 FROM test_logins LIMIT 1"),
        ("secret_requests", "SELECT 1 FROM secret_requests LIMIT 1"),
        ("secrets", "SELECT 1 FROM secrets LIMIT 1"),
    ];

    for (table, sql) in checks {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(|error| io::Error::other(format!("inspect {table} table: {error}")))?;
        if !exists {
            continue;
        }
        let has_row = match conn.query_row(sql, [], |_| Ok(true)) {
            Ok(true) => true,
            Ok(false) => false,
            Err(rusqlite::Error::QueryReturnedNoRows) => false,
            Err(error) => {
                return Err(io::Error::other(format!(
                    "query encrypted rows in {table}: {error}"
                )));
            }
        };
        if has_row {
            return Ok(true);
        }
    }

    Ok(false)
}

fn has_nonempty_env(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.to_string_lossy().trim().is_empty())
}

fn sync_key_and_parent(key_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(key_path)?.sync_all()?;
        if let Some(parent) = key_path.parent() {
            fs::File::open(parent)?.sync_all()?;
        }
    }
    #[cfg(not(unix))]
    let _ = key_path;
    Ok(())
}

fn warn_legacy_app_key_once(key_path: &Path) {
    static WARNED_LEGACY_APP_KEY: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if !WARNED_LEGACY_APP_KEY.swap(true, std::sync::atomic::Ordering::AcqRel) {
        eprintln!(
            "conn-server: detected legacy {LEGACY_APP_KEY_ENV} in environment while {APP_KEY_ENV} is unset; ignoring {LEGACY_APP_KEY_ENV} and using {}. If you intended to override Conn's Laravel encryption key, rename {LEGACY_APP_KEY_ENV} to {APP_KEY_ENV} (and {LEGACY_APP_PREVIOUS_KEYS_ENV} to {APP_PREVIOUS_KEYS_ENV}).",
            key_path.display()
        );
    }
}

/// Resolves `APP_KEY` from an explicit env override or loads/generates `<state-dir>/laravel-app.key`
/// under `acquire_migration_lock` so no boot can accept an unsynced newly-created key file.
#[cfg(test)]
fn load_or_create_app_key(
    state_dir: &Path,
    env_override: Option<&str>,
) -> Result<(String, PathBuf), LaravelAppError> {
    load_or_create_app_key_with_legacy_hint(state_dir, env_override, false)
}

fn load_or_create_app_key_with_legacy_hint(
    state_dir: &Path,
    env_override: Option<&str>,
    legacy_app_key_set: bool,
) -> Result<(String, PathBuf), LaravelAppError> {
    fs::create_dir_all(state_dir)?;
    let key_path = state_dir.join(APP_KEY_FILE);
    if let Some(override_key) = env_override.map(str::trim).filter(|key| !key.is_empty()) {
        let validated = validate_aes256_app_key(override_key)?;
        return Ok((validated, key_path));
    }
    // Always hold `acquire_migration_lock` across key check-or-publish and sync the key + parent
    // directory on open so a retry after a failed directory sync can never accept an unsynced key.
    let _lock = acquire_migration_lock(state_dir)?;
    if key_path.try_exists()? {
        let existing = fs::read_to_string(&key_path)?;
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            let validated = validate_aes256_app_key(trimmed)?;
            sync_key_and_parent(&key_path)?;
            if legacy_app_key_set {
                warn_legacy_app_key_once(&key_path);
            }
            return Ok((validated, key_path));
        }
    }
    let db_path = state_dir.join(APP_DB_FILE);
    if db_has_encrypted_rows(&db_path)? {
        let legacy_hint = if legacy_app_key_set {
            format!(
                " (detected legacy {LEGACY_APP_KEY_ENV} in environment; {LEGACY_APP_KEY_ENV} is ignored since PR #597 — rename it to {APP_KEY_ENV} and rename {LEGACY_APP_PREVIOUS_KEYS_ENV} to {APP_PREVIOUS_KEYS_ENV})"
            )
        } else {
            String::new()
        };
        return Err(LaravelAppError::MissingKeyForEncryptedDb {
            key_path: key_path.display().to_string(),
            db_path: db_path.display().to_string(),
            legacy_hint,
        });
    }
    let generated = Encrypter::generate_key(Cipher::Aes256Cbc);
    let created = write_new_private_key(&key_path, &generated)?;
    sweep_abandoned_key_tmp_files(state_dir);
    Ok(created)
}

/// Atomically creates `<state-dir>/laravel-app.key` (`0600`) without clobbering a key written by
/// a concurrent process. Writes to a private `laravel-app.key.tmp-<uuid>` file, `sync_all()`s it,
/// publishes via exclusive `hard_link`, removes the temp file, and syncs the parent directory
/// (removing the freshly linked key if parent directory sync fails while holding the migration
/// lock). On `AlreadyExists`, syncs, reads, and validates the winning key without overwriting it.
fn write_new_private_key(
    key_path: &Path,
    generated: &str,
) -> Result<(String, PathBuf), LaravelAppError> {
    write_new_private_key_with_dir_sync(key_path, generated, |parent| {
        #[cfg(unix)]
        {
            fs::File::open(parent)?.sync_all()?;
        }
        #[cfg(not(unix))]
        let _ = parent;
        Ok(())
    })
}

fn write_new_private_key_with_dir_sync(
    key_path: &Path,
    generated: &str,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(String, PathBuf), LaravelAppError> {
    use std::io::Write as _;

    let parent = key_path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "key_path has no parent"))?;
    let tmp_path = parent.join(format!("{APP_KEY_TMP_PREFIX}{}", conn_support::uuid_v4()));

    let link_result = (|| -> io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        file.write_all(format!("{generated}\n").as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::hard_link(&tmp_path, key_path)
    })();
    let _ = fs::remove_file(&tmp_path);

    match link_result {
        Ok(()) => {
            if let Err(error) = sync_parent(parent) {
                let _ = fs::remove_file(key_path);
                return Err(LaravelAppError::Io(error));
            }
            Ok((generated.to_owned(), key_path.to_path_buf()))
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let existing = fs::read_to_string(key_path)?;
            let validated = validate_aes256_app_key(&existing)?;
            sync_key_and_parent(key_path)?;
            Ok((validated, key_path.to_path_buf()))
        }
        Err(error) => Err(LaravelAppError::Io(error)),
    }
}

/// Ensures `<state-dir>/app.sqlite` exists with owner-only `0600` permissions before SQLite
/// opens it, and repairs permissions on any pre-existing database or WAL sidecar files.
fn ensure_private_sqlite_file(db_path: &Path) -> io::Result<()> {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(db_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = file;
    tighten_sqlite_sidecar_permissions(db_path)
}

/// Tightens `<state-dir>/app.sqlite` and its live `-wal` / `-shm` sidecars to `0600` on Unix.
pub fn tighten_sqlite_sidecar_permissions(db_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for suffix in ["", "-wal", "-shm"] {
            let mut path = db_path.as_os_str().to_os_string();
            path.push(suffix);
            let path = PathBuf::from(path);
            match fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    #[cfg(not(unix))]
    let _ = db_path;
    Ok(())
}

// Register migrations explicitly with a deterministic content fingerprint from `build.rs` instead
// of `laravel::db::migrations!`, whose proc-macro embeds `SystemTime::now() ^ process::id()` into
// the compiled binary and breaks byte-reproducible release builds.
const fn parse_hex_u64(hex: &str) -> u64 {
    let bytes = hex.as_bytes();
    assert!(
        bytes.len() == 16,
        "CONN_APP_DB_MIGRATIONS_FINGERPRINT must be 16 hex chars"
    );
    let mut value: u64 = 0;
    let mut index = 0;
    while index < bytes.len() {
        let nibble = match bytes[index] {
            b'0'..=b'9' => bytes[index] - b'0',
            b'a'..=b'f' => bytes[index] - b'a' + 10,
            b'A'..=b'F' => bytes[index] - b'A' + 10,
            _ => panic!("CONN_APP_DB_MIGRATIONS_FINGERPRINT contains non-hex byte"),
        };
        value = (value << 4) | (nibble as u64);
        index += 1;
    }
    value
}

const APP_MIGRATIONS_BUILD: u64 = parse_hex_u64(env!("CONN_APP_DB_MIGRATIONS_FINGERPRINT"));

macro_rules! define_app_migrations {
    ( $( $module:ident => ($name:literal, $file:literal $(,)?) ),* $(,)? ) => {
        #[cfg(test)]
        const APP_MIGRATION_NAMES: &[&str] = &[ $( $name ),* ];

        #[path = "../database/migrations"]
        mod __app_migrations_migrations {
            $(
                #[path = $file]
                mod $module;
            )*

            pub(super) fn load() -> ::laravel::db::Migrations {
                $(
                    fn $module<'a>(
                        tx: &'a mut ::laravel::db::Transaction<'_>,
                    ) -> ::laravel::db::__StepFuture<'a> {
                        ::std::boxed::Box::pin(self::$module::migrate(tx))
                    }
                )*
                ::laravel::db::Migrations::__new(
                    super::APP_MIGRATIONS_BUILD,
                    ::core::cfg!(test),
                    ::std::vec![
                        $(
                            ::laravel::db::__Migration::__new(
                                $name,
                                ::laravel::db::__Step::Transaction($module),
                            ),
                        )*
                    ],
                )
            }
        }

        fn app_migrations() -> ::laravel::db::Migrations {
            __app_migrations_migrations::load()
        }
    };
}

define_app_migrations!(
    __0 => (
        "2026_12_01_000001_create_pull_request_review_guides_table",
        "2026_12_01_000001_create_pull_request_review_guides_table.rs",
    ),
    __1 => (
        "2026_12_01_000002_create_test_logins_table",
        "2026_12_01_000002_create_test_logins_table.rs",
    ),
    __2 => (
        "2026_12_01_000003_create_annotations_table",
        "2026_12_01_000003_create_annotations_table.rs",
    ),
    __3 => (
        "2026_12_01_000004_create_secret_requests_table",
        "2026_12_01_000004_create_secret_requests_table.rs",
    ),
    __4 => (
        "2026_12_01_000005_create_scheduled_tasks_tables",
        "2026_12_01_000005_create_scheduled_tasks_tables.rs",
    ),
    __5 => (
        "2026_12_01_000006_create_auth_tables",
        "2026_12_01_000006_create_auth_tables.rs",
    ),
    __6 => (
        "2026_12_02_000007_harden_annotations_and_webhook_replay_keys",
        "2026_12_02_000007_harden_annotations_and_webhook_replay_keys.rs",
    ),
    __7 => (
        "2026_12_02_000008_add_webhook_delivery_dispatch_state",
        "2026_12_02_000008_add_webhook_delivery_dispatch_state.rs",
    ),
    __8 => (
        "2026_12_06_000009_add_queued_thread_id_to_annotations",
        "2026_12_06_000009_add_queued_thread_id_to_annotations.rs",
    ),
    __9 => (
        "2026_12_11_000010_add_claimed_by_thread_id_to_annotations",
        "2026_12_11_000010_add_claimed_by_thread_id_to_annotations.rs",
    ),
    __10 => (
        "2026_12_19_000011_add_source_owner_to_annotations",
        "2026_12_19_000011_add_source_owner_to_annotations.rs",
    ),
    __11 => (
        "2026_12_21_000012_drop_t3_auth",
        "2026_12_21_000012_drop_t3_auth.rs",
    ),
);

/// Builds the synchronous `laravel::Application` for non-`serve` CLI commands.
///
/// Must be called outside any Tokio runtime before invoking [`Application::run`].
pub fn build_cli_application_with(
    state_dir: &Path,
    discover_crate: Option<&'static str>,
    configure_services: Option<ServiceConfigurator>,
    configure_commands: CommandConfigurator,
) -> Result<Application, LaravelAppError> {
    let app_key_override = std::env::var(APP_KEY_ENV).ok();
    let (app_key, _key_path) = load_or_create_app_key_with_legacy_hint(
        state_dir,
        app_key_override.as_deref(),
        has_nonempty_env(LEGACY_APP_KEY_ENV),
    )?;
    let db_path = state_dir.join(APP_DB_FILE);
    ensure_private_sqlite_file(&db_path)?;

    let connection = sqlite_connection_config(&db_path);

    build_cli_app_with_connection(
        state_dir.to_string_lossy().into_owned(),
        app_key,
        connection,
        discover_crate,
        configure_services,
        configure_commands,
    )
}

/// Builds an ephemeral, read-only `laravel::Application` for CLI `--help` / inspection without
/// touching or creating any files in the state directory.
pub fn build_cli_application_ephemeral_with(
    discover_crate: Option<&'static str>,
    configure_services: Option<ServiceConfigurator>,
    configure_commands: CommandConfigurator,
) -> Result<Application, LaravelAppError> {
    let app_key = match std::env::var(APP_KEY_ENV)
        .ok()
        .map(|k| k.trim().to_owned())
        .filter(|k| !k.is_empty())
    {
        Some(raw) => validate_aes256_app_key(&raw)?,
        None => Encrypter::generate_key(Cipher::Aes256Cbc),
    };
    let sqlite_options = SqliteOptions::new().in_memory(true);
    let mut connection = ConnectionConfig::sqlite(sqlite_options);
    connection.max_connections = 1;

    build_cli_app_with_connection(
        NO_BASE_PATH.to_owned(),
        app_key,
        connection,
        discover_crate,
        configure_services,
        configure_commands,
    )
}

fn build_cli_app_with_connection(
    base_path: String,
    app_key: String,
    connection: ConnectionConfig,
    discover_crate: Option<&'static str>,
    configure_services: Option<ServiceConfigurator>,
    configure_commands: CommandConfigurator,
) -> Result<Application, LaravelAppError> {
    let mut pairs = vec![
        ("APP_NAME", "conn-server".to_owned()),
        ("APP_ENV", "production".to_owned()),
        ("APP_DEBUG", "false".to_owned()),
        ("APP_KEY", app_key),
        ("APP_BASE_PATH", base_path),
        ("DB_CONNECTION", "sqlite".to_owned()),
        ("CACHE_STORE", "memory".to_owned()),
        ("SESSION_DRIVER", "memory".to_owned()),
        ("QUEUE_CONNECTION", "sync".to_owned()),
        ("BROADCAST_CONNECTION", "discard".to_owned()),
        ("MAIL_MAILER", "log".to_owned()),
        ("SMS_SENDER", "log".to_owned()),
        ("FEATURE_STORE", "memory".to_owned()),
        ("WORKFLOW_STORE", "memory".to_owned()),
    ];
    let previous_keys = std::env::var(APP_PREVIOUS_KEYS_ENV).ok();
    if let Some(validated) = validate_previous_keys(previous_keys.as_deref())? {
        pairs.push(("APP_PREVIOUS_KEYS", validated));
    }

    let env = Env::from_iter(pairs);

    let app = Application::configure()
        .replace_env(env)
        .with_config(move |config, _| {
            config.database.default = "sqlite".to_owned();
            config.database.add_connection("sqlite", connection);
        })
        .with_services(move |registrar| {
            if let Some(services_fn) = configure_services {
                services_fn(registrar);
            }
            if let Some(crate_name) = discover_crate {
                registrar.discover(crate_name);
            }
        })
        .with_migrations(app_migrations())
        .with_commands(move |commands, _| {
            configure_commands(commands);
        })
        .try_create()?;
    app.encrypter()
        .map_err(|error| LaravelAppError::InvalidKey(error.to_string()))?;

    Ok(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "conn-laravel-app-{label}-{}-{}",
                std::process::id(),
                conn_support::uuid_v4()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn app_key_persists_with_0600_permissions_and_env_override_wins() {
        let dir = TempDir::new("app-key");
        let first = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("first boot");
        let key_path = dir.0.join(APP_KEY_FILE);
        assert!(key_path.exists(), "laravel-app.key should be written");
        let stored_key = fs::read_to_string(&key_path)
            .expect("read key file")
            .trim()
            .to_owned();
        assert!(
            stored_key.starts_with("base64:"),
            "generated key should use Laravel base64: format"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&key_path)
                .expect("key metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "laravel-app.key must have 0600 permissions");
        }
        assert_eq!(
            first.app().config().app.key.as_deref(),
            Some(stored_key.as_str()),
            "booted app should load the generated key"
        );
        first.shutdown().await;

        let second = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("second boot");
        assert_eq!(
            second.app().config().app.key.as_deref(),
            Some(stored_key.as_str()),
            "second boot should reuse persisted key"
        );
        second.shutdown().await;

        let override_key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let overridden = AppHandle::boot_with_options(&dir.0, Some(override_key.clone()), None)
            .await
            .expect("override boot");
        assert_eq!(
            overridden.app().config().app.key.as_deref(),
            Some(override_key.as_str()),
            "APP_KEY override must take precedence over key file"
        );
        let still_on_disk = fs::read_to_string(&key_path)
            .expect("key file unchanged")
            .trim()
            .to_owned();
        assert_eq!(
            still_on_disk, stored_key,
            "APP_KEY override must not overwrite persisted key file"
        );
        overridden.shutdown().await;
    }

    #[tokio::test]
    async fn app_sqlite_auto_migrates_and_reboots_idempotently() {
        let dir = TempDir::new("migrations");
        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("initial boot");
        assert!(
            dir.0.join(APP_DB_FILE).exists(),
            "app.sqlite should be created in state_dir"
        );
        for table in [
            "pull_request_review_guides",
            "test_logins",
            "legacy_imports",
            "annotations",
            "annotation_project_sequences",
            "annotation_tombstones",
            "secret_requests",
            "scheduled_tasks",
            "scheduled_task_webhook_deliveries",
            "scheduled_task_webhook_replay_keys",
            "auth_sessions",
            "pairing_links",
            "auth_meta",
        ] {
            let has_table = app
                .scope(async || {
                    laravel::db::default_connection()?
                        .schema()
                        .has_table(table)
                        .await
                })
                .await
                .expect("schema check");
            assert!(has_table, "{table} table must be created by auto-migration");
        }
        app.shutdown().await;

        let rebooted = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("idempotent reboot");
        let ran: Vec<String> = rebooted
            .scope(async || -> laravel::Result<Vec<String>> {
                let rows = laravel::db::query!("SELECT migration FROM migrations")
                    .select()
                    .await?;
                rows.into_iter()
                    .map(|row| row.try_get::<String>("migration"))
                    .collect()
            })
            .await
            .expect("query migrations table");
        for expected in [
            "2026_12_01_000001_create_pull_request_review_guides_table",
            "2026_12_01_000002_create_test_logins_table",
            "2026_12_01_000003_create_annotations_table",
            "2026_12_01_000004_create_secret_requests_table",
            "2026_12_01_000005_create_scheduled_tasks_tables",
            "2026_12_01_000006_create_auth_tables",
            "2026_12_02_000007_harden_annotations_and_webhook_replay_keys",
            "2026_12_02_000008_add_webhook_delivery_dispatch_state",
            "2026_12_06_000009_add_queued_thread_id_to_annotations",
            "2026_12_11_000010_add_claimed_by_thread_id_to_annotations",
            "2026_12_19_000011_add_source_owner_to_annotations",
            "2026_12_21_000012_drop_t3_auth",
        ] {
            assert!(
                ran.iter().any(|name| name == expected),
                "migrations table must record {expected}: {ran:?}"
            );
        }
        rebooted.shutdown().await;
    }

    /// Runs again as a child process, whose environment and working directory belong to another
    /// Laravel project.
    #[test]
    fn embedded_db_ignores_foreign_env() {
        const CHILD_STATE_DIR: &str = "CONN_TEST_FOREIGN_ENV_STATE_DIR";
        let foreign_key = "f".repeat(32);
        if let Some(state_dir) = std::env::var_os(CHILD_STATE_DIR) {
            assert_foreign_env_ignored(Path::new(&state_dir), &foreign_key);
            return;
        }

        let state = TempDir::new("foreign-env-state");
        let project = TempDir::new("foreign-env-project");
        let foreign_db = project.0.join("foreign.sqlite");
        fs::write(&foreign_db, b"").expect("foreign database");
        fs::write(project.0.join(".env"), "APP_NAME=foreign\nAPP_LOCALE=es\n").expect(".env");
        // Not a translation file, so an application that reads it cannot start.
        fs::create_dir(project.0.join("lang")).expect("lang");
        fs::write(project.0.join("lang/en.json"), "[]").expect("lang/en.json");
        let entries = || {
            let mut names: Vec<_> = fs::read_dir(&project.0)
                .expect("list project")
                .map(|entry| entry.expect("entry").file_name())
                .collect();
            names.sort();
            names
        };
        let before = entries();

        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "tests::embedded_db_ignores_foreign_env"])
            .current_dir(&project.0)
            .env(CHILD_STATE_DIR, &state.0)
            .env("APP_NAME", "foreign")
            .env("APP_ENV", "local")
            .env("APP_DEBUG", "true")
            .env("APP_KEY", &foreign_key)
            .env("APP_PREVIOUS_KEYS", &foreign_key)
            .env("APP_BASE_PATH", &project.0)
            .env("APP_LOCALE", "es")
            .env("APP_FALLBACK_LOCALE", "es")
            .env("ASSET_URL", "https://cdn.example.test")
            .env("DB_CONNECTION", "pgsql")
            .env("DB_URL", "postgres://127.0.0.1:1/foreign")
            .env("DATABASE_URL", "postgres://127.0.0.1:1/foreign")
            .env("DB_DATABASE", &foreign_db)
            .env("CACHE_STORE", "database")
            .env("SESSION_DRIVER", "database")
            .env("QUEUE_CONNECTION", "database")
            .env("LARAVEL_CLOUD", "1")
            .output()
            .expect("run child");
        assert!(
            out.status.success(),
            "child failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "the child ran this test"
        );
        assert_eq!(entries(), before, "the project gains no files");
        assert_eq!(
            fs::metadata(&foreign_db).expect("foreign database").len(),
            0,
            "the project's database is untouched"
        );
    }

    fn assert_foreign_env_ignored(state_dir: &Path, foreign_key: &str) {
        fn assert_config(app: &Application, foreign_key: &str) {
            let config = app.config();
            assert_eq!(config.app.name, "conn-server");
            assert_eq!(config.app.env.as_str(), "production");
            assert!(!config.app.debug, "debug stays off");
            assert!(!config.app.laravel_cloud, "not Laravel Cloud");
            assert_ne!(config.app.key.as_deref(), Some(foreign_key));
            assert_eq!(config.app.asset_url, None);
            assert_eq!(config.app.locale, "en");
            assert_eq!(config.app.fallback_locale, "en");
            assert_eq!(config.database.default, "sqlite");
        }

        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                let app = AppHandle::boot(state_dir).await.expect("boot");
                assert_config(app.app(), foreign_key);
                assert_eq!(app.app().config().app.base_path, state_dir);
                let file: String = app
                    .scope(async || -> laravel::Result<String> {
                        let rows = laravel::db::query!("PRAGMA database_list").select().await?;
                        rows[0].try_get("file")
                    })
                    .await
                    .expect("database file");
                assert_eq!(
                    fs::canonicalize(file).expect("open database"),
                    fs::canonicalize(state_dir.join(APP_DB_FILE)).expect("app.sqlite")
                );
                app.shutdown().await;
            });

        let cli = build_cli_application_with(state_dir, None, None, Box::new(|_| {}))
            .expect("CLI application");
        assert_config(&cli, foreign_key);
        let help = build_cli_application_ephemeral_with(None, None, Box::new(|_| {}))
            .expect("the --help application ignores lang/ in the working directory");
        assert_config(&help, foreign_key);
        let _router = build_ephemeral_router(Box::new(|_| {}), Box::new(|_| {}))
            .expect("the ephemeral router ignores lang/ in the working directory");
    }

    /// `app.sqlite` as `laravel-rust` 0.4.0 wrote it, with rows encrypted under a synthetic key.
    #[tokio::test]
    async fn encrypted_rows_survive_reopen_and_rotation() {
        use laravel::model::create;
        use models::{SecretRequest, TestLogin};

        type Stored = Vec<(String, String)>;
        type Read = Vec<Option<(String, Option<String>)>>;

        /// Every migration with its batch, and every ciphertext, as the file holds them.
        fn stored(path: &Path) -> (Stored, Stored) {
            let db = rusqlite::Connection::open(path).expect("open app.sqlite");
            let rows = |sql: &str| {
                db.prepare(sql)
                    .expect("prepare")
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                    .expect("query")
                    .collect::<rusqlite::Result<Stored>>()
                    .expect("rows")
            };
            (
                rows("SELECT migration, id || ':' || batch FROM migrations ORDER BY id"),
                rows(
                    "SELECT login_id, password || '|' || COALESCE(otp_secret, '') FROM test_logins
                     UNION ALL SELECT reference, value FROM secret_requests",
                ),
            )
        }

        /// The logins, oldest first. `None` is a row that this key cannot decrypt.
        async fn logins(app: &AppHandle) -> Read {
            app.scope(async || {
                let mut read = Vec::new();
                for id in ["login-040", "login-070"] {
                    let row = TestLogin::query()
                        .filter(TestLogin::login_id.eq(id))
                        .first()
                        .await;
                    match row {
                        Ok(None) => {}
                        Ok(Some(row)) => read.push(Some((
                            row.password.into_inner(),
                            row.otp_secret.map(laravel::crypt::Encrypted::into_inner),
                        ))),
                        Err(error) => {
                            let text = format!("{error:#}");
                            assert!(
                                text.contains("decoding column password: The MAC is invalid"),
                                "a decryption failure: {text}"
                            );
                            assert!(!text.contains("synthetic-"), "no plaintext: {text}");
                            read.push(None);
                        }
                    }
                }
                read
            })
            .await
        }

        let old = || {
            Some((
                "synthetic-password-040".to_owned(),
                Some("synthetic-otp-040".to_owned()),
            ))
        };
        let new = || Some(("synthetic-password-070".to_owned(), None));
        let old_key = "c".repeat(32);
        let new_key = "d".repeat(32);

        let dir = TempDir::new("encrypted-rows");
        let path = dir.0.join(APP_DB_FILE);
        rusqlite::Connection::open(&path)
            .expect("create app.sqlite")
            .execute_batch(include_str!("../fixtures/app-sqlite-0.4.0.sql"))
            .expect("load the 0.4.0 database");
        let (migrations, old_rows) = stored(&path);
        assert_eq!(migrations.len(), APP_MIGRATION_NAMES.len());

        // The old key, twice: old rows decrypt and no migration runs again.
        for _ in 0..2 {
            let app = AppHandle::boot_with_options(&dir.0, Some(old_key.clone()), None)
                .await
                .expect("reopen");
            assert_eq!(logins(&app).await, [old()]);
            let secret = app
                .scope(async || SecretRequest::query().first().await)
                .await
                .expect("read secret")
                .expect("secret row");
            assert_eq!(secret.value.into_inner(), "synthetic-secret-040");
            app.shutdown().await;
            assert_eq!(stored(&path), (migrations.clone(), old_rows.clone()));
        }

        // Rotated, with the old key as a previous key: both generations are readable.
        let rotated = || {
            AppHandle::boot_with_keys(&dir.0, Some(new_key.clone()), Some(old_key.clone()), None)
        };
        let app = rotated().await.expect("rotate");
        app.scope(async || {
            create!(TestLogin {
                login_id: "login-070",
                label: "Synthetic",
                url: "https://example.test",
                username: "synthetic-user",
                password: "synthetic-password-070".to_owned(),
                otp_secret: None,
                created_by: "test",
                created_at_iso: "2026-12-27T00:00:00.000Z",
            })
            .await
        })
        .await
        .expect("write under the new key");
        assert_eq!(logins(&app).await, [old(), new()]);
        app.shutdown().await;
        let rows = stored(&path);

        // Without the old key its row fails to decrypt, and stays as it was.
        let app = AppHandle::boot_with_options(&dir.0, Some(new_key.clone()), None)
            .await
            .expect("boot without the old key");
        assert_eq!(logins(&app).await, [None, new()]);
        app.shutdown().await;
        assert_eq!(stored(&path), rows, "a failed read changes nothing");
        assert!(old_rows.iter().all(|row| rows.1.contains(row)));

        let app = rotated().await.expect("restore the previous key");
        assert_eq!(logins(&app).await, [old(), new()]);
        app.shutdown().await;
        assert_eq!(stored(&path), rows);
    }

    #[tokio::test]
    async fn drop_upstream_auth_preserves_native_sessions() {
        let dir = TempDir::new("auth-migration");
        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .unwrap();
        let path = app.db_path().to_owned();
        app.shutdown().await;
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            let column = undo_auth_drop(&db).unwrap();
            db.execute_batch(&format!(
                "INSERT INTO auth_sessions
                    (session_id, token_hash, subject, scopes_json, issued_at_ms, expires_at_ms, {column})
                 VALUES ('native', 'hash', 'owner', '[]', 1, 200, 0),
                        ('old', 'legacy', 'owner', '[]', 1, 200, 1);"
            ))
            .unwrap();
        }
        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .unwrap();
        let db = rusqlite::Connection::open(path).unwrap();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM auth_sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let hash: String = db.query_row(
            "SELECT token_hash FROM auth_sessions WHERE session_id = 'native' AND expires_at_ms = 200",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(hash, "hash");
        let left: i64 = db
            .query_row(
                "SELECT (SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'auth_spent%')
                   + (SELECT COUNT(*) FROM pragma_table_info('auth_sessions') WHERE name LIKE '%signed')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0, "the table and the column are gone");
        app.shutdown().await;
    }

    /// The owner migration is additive: a row written before it keeps every value and gets no
    /// owner, so it stays visible to every thread of its project.
    #[tokio::test]
    async fn annotation_owner_migration_keeps_legacy_rows_ownerless() {
        const OWNER_MIGRATION: &str = "2026_12_19_000011_add_source_owner_to_annotations";
        let dir = TempDir::new("owner-migration");
        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("initial boot");
        // Roll the table back to its shape before the migration and write a legacy row.
        app.scope(async || -> laravel::Result<()> {
            laravel::db::query!("DROP INDEX annotations_project_source_thread")
                .statement()
                .await?;
            laravel::db::query!("DROP INDEX annotations_project_source_draft")
                .statement()
                .await?;
            laravel::db::query!("ALTER TABLE annotations DROP COLUMN source_thread_id")
                .statement()
                .await?;
            laravel::db::query!("ALTER TABLE annotations DROP COLUMN source_draft_id")
                .statement()
                .await?;
            laravel::db::query!("DELETE FROM migrations WHERE migration = {OWNER_MIGRATION}")
                .statement()
                .await?;
            laravel::db::query!(
                "INSERT INTO annotations ( \
                    project_id, annotation_id, number, revision, status, comment, question, \
                    has_screenshot, created_at_iso, payload_json, claimed_by_thread_id, \
                    created_at, updated_at \
                 ) VALUES ( \
                    'p', 'legacy', 1, 1, 'in_progress', 'Old pin', 0, \
                    0, '2026-12-01T00:00:00.000Z', '{{}}', 'holder', \
                    '2026-12-01 00:00:00', '2026-12-01 00:00:00' \
                 )"
            )
            .statement()
            .await?;
            Ok(())
        })
        .await
        .expect("roll back the owner migration");
        app.shutdown().await;

        let rebooted = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("reboot runs the owner migration again");
        let (row, indexes) = rebooted
            .scope(async || -> laravel::Result<_> {
                let row = laravel::db::query!(
                    "SELECT comment, status, claimed_by_thread_id, source_thread_id, \
                            source_draft_id \
                     FROM annotations WHERE annotation_id = 'legacy'"
                )
                .select()
                .await?
                .into_iter()
                .next()
                .expect("legacy row survives");
                let row = (
                    row.try_get::<String>("comment")?,
                    row.try_get::<String>("status")?,
                    row.try_get::<Option<String>>("claimed_by_thread_id")?,
                    row.try_get::<Option<String>>("source_thread_id")?,
                    row.try_get::<Option<String>>("source_draft_id")?,
                );
                let indexes = laravel::db::query!(
                    "SELECT name FROM sqlite_master \
                     WHERE type = 'index' AND tbl_name = 'annotations' ORDER BY name"
                )
                .select()
                .await?
                .into_iter()
                .map(|row| row.try_get::<String>("name"))
                .collect::<laravel::Result<Vec<_>>>()?;
                Ok((row, indexes))
            })
            .await
            .expect("read migrated table");
        assert_eq!(
            row,
            (
                "Old pin".to_owned(),
                "in_progress".to_owned(),
                Some("holder".to_owned()),
                None,
                None
            )
        );
        for index in [
            "annotations_project_source_thread",
            "annotations_project_source_draft",
        ] {
            assert!(
                indexes.iter().any(|name| name == index),
                "{index} missing: {indexes:?}"
            );
        }
        rebooted.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sqlite_file_and_wal_sidecars_have_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("sqlite-perms");
        let db_path = dir.0.join(APP_DB_FILE);

        // Pre-create app.sqlite with overly permissive 0644 mode to verify boot repairs it.
        fs::write(&db_path, b"").expect("pre-create db");
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644)).expect("set 0644");

        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("boot app");

        // Trigger a live WAL write so -wal and -shm sidecars are guaranteed to exist.
        app.scope(async || {
            let _ = laravel::db::query!("SELECT 1")
                .select()
                .await
                .expect("ping sqlite");
        })
        .await;

        for suffix in ["", "-wal", "-shm"] {
            let mut raw = db_path.as_os_str().to_os_string();
            raw.push(suffix);
            let path = PathBuf::from(raw);
            assert!(
                path.exists(),
                "expected SQLite file {} to exist while pool is open",
                path.display()
            );
            let mode = fs::metadata(&path)
                .expect("stat sqlite file")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode,
                0o600,
                "SQLite file {} must be 0600, got {:o}",
                path.display(),
                mode
            );
        }

        app.shutdown().await;
    }

    #[test]
    fn concurrent_first_boot_key_creation_agrees_on_single_key() {
        let dir = TempDir::new("concurrent-key");
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let state_dir = dir.0.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                load_or_create_app_key(&state_dir, None)
                    .expect("concurrent key creation must succeed")
                    .0
            }));
        }
        let keys: Vec<String> = handles
            .into_iter()
            .map(|h| h.join().expect("join thread"))
            .collect();
        let on_disk = fs::read_to_string(dir.0.join(APP_KEY_FILE))
            .expect("read winning key")
            .trim()
            .to_owned();
        assert!(!on_disk.is_empty());
        for key in keys {
            assert_eq!(
                key, on_disk,
                "every concurrent caller must observe the exact same winning key"
            );
        }
    }

    #[test]
    fn validate_aes256_app_key_rejects_short_and_malformed_keys() {
        // 16-byte AES-128 key must be rejected.
        let aes128_b64 = Encrypter::generate_key(Cipher::Aes128Cbc);
        let err = validate_aes256_app_key(&aes128_b64).unwrap_err();
        assert!(
            matches!(err, LaravelAppError::InvalidKey(_)),
            "expected InvalidKey for AES-128 key, got: {err}"
        );
        assert!(
            err.to_string().contains("32-byte AES-256"),
            "error should explain 32-byte requirement: {err}"
        );

        // Invalid base64 must be rejected.
        assert!(matches!(
            validate_aes256_app_key("base64:!!!not-base64!!!"),
            Err(LaravelAppError::InvalidKey(_))
        ));

        // 32-byte AES-256 key must be accepted.
        let aes256_b64 = Encrypter::generate_key(Cipher::Aes256Cbc);
        assert_eq!(
            validate_aes256_app_key(&aes256_b64).expect("valid aes256"),
            aes256_b64
        );
    }

    #[tokio::test]
    async fn refuses_to_regenerate_missing_key_when_encrypted_rows_exist() {
        let dir = TempDir::new("missing-key-encrypted-db");
        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("initial boot");

        // Insert a test_login row into app.sqlite.
        app.scope(async || {
            laravel::db::query!(
                "INSERT INTO test_logins (login_id, label, url, username, password, created_by, created_at_iso)
                 VALUES ('id-1', 'demo', 'https://example.test', 'user', 'enc-pw', 'test', '2026-01-01T00:00:00Z')"
            )
            .statement()
            .await
            .expect("insert test_login");
        })
        .await;
        app.shutdown().await;

        // Remove laravel-app.key and verify boot refuses to silently generate a new one.
        let key_path = dir.0.join(APP_KEY_FILE);
        let saved_key = fs::read_to_string(&key_path).expect("read key");
        fs::remove_file(&key_path).expect("remove key");

        let err = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, LaravelAppError::MissingKeyForEncryptedDb { .. }),
            "expected MissingKeyForEncryptedDb, got: {err}"
        );
        assert!(
            !key_path.exists(),
            "must not write a fresh laravel-app.key when refusing regeneration"
        );

        // Explicit override key still succeeds.
        let recovered =
            AppHandle::boot_with_options(&dir.0, Some(saved_key.trim().to_owned()), None)
                .await
                .expect("boot with explicit override key");
        recovered.shutdown().await;
    }

    #[tokio::test]
    async fn concurrent_first_boot_migrations_succeed_without_race() {
        let dir = TempDir::new("concurrent-migrate");
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let state_dir = dir.0.clone();
            tasks.spawn(async move { AppHandle::boot_with_options(&state_dir, None, None).await });
        }
        let mut handles = Vec::new();
        while let Some(res) = tasks.join_next().await {
            let handle = res
                .expect("task should not panic")
                .expect("concurrent boot + migrate must succeed");
            handles.push(handle);
        }
        for handle in handles {
            handle.shutdown().await;
        }
    }

    #[tokio::test]
    async fn boot_rejects_non_canonical_base64_padding_key_and_sweeps_abandoned_tmp_files() {
        let dir = TempDir::new("non-canonical-key");
        // 32 zero bytes in canonical standard base64 ends with `A=`; changing the last data char
        // to `B` sets a non-zero trailing padding bit which Laravel's `Encrypter::new` rejects.
        let non_canonical = "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAB=".to_owned();

        assert!(
            matches!(
                validate_aes256_app_key(&non_canonical),
                Err(LaravelAppError::InvalidKey(_))
            ),
            "non-canonical base64 padding must be rejected by validate_aes256_app_key"
        );
        let active_err = AppHandle::boot_with_options(&dir.0, Some(non_canonical.clone()), None)
            .await
            .unwrap_err();
        assert!(
            matches!(active_err, LaravelAppError::InvalidKey(_)),
            "boot must reject non-canonical active key, got: {active_err}"
        );
        let prev_err = AppHandle::boot_with_keys(&dir.0, None, Some(non_canonical), None)
            .await
            .unwrap_err();
        assert!(
            matches!(prev_err, LaravelAppError::InvalidKey(_)),
            "boot must reject non-canonical CONN_LARAVEL_APP_PREVIOUS_KEYS entry, got: {prev_err}"
        );

        // Abandoned temp key files must be swept during boot recovery.
        let abandoned_new = dir.0.join(format!("{APP_KEY_TMP_PREFIX}deadbeef"));
        let abandoned_old = dir.0.join("laravel-app.key.old-uuid.tmp");
        fs::write(&abandoned_new, b"stale").expect("write abandoned tmp");
        fs::write(&abandoned_old, b"stale-old").expect("write legacy abandoned tmp");

        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("normal boot succeeds");
        assert!(
            !abandoned_new.exists(),
            "boot recovery must sweep abandoned laravel-app.key.tmp-* files"
        );
        assert!(
            !abandoned_old.exists(),
            "boot recovery must sweep legacy abandoned laravel-app.key.*.tmp files"
        );
        app.shutdown().await;
    }

    #[tokio::test]
    async fn migration_000007_preserves_max_expires_at_when_deduplicating_replay_keys() {
        let dir = TempDir::new("mig-000007-max-expiry");
        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("initial boot");
        let db_path = app.db_path().to_path_buf();
        app.shutdown().await;

        // Rewind migration 000007 and seed duplicate `(task_id, replay_key, delivery_id)` rows
        // where the older row has a LONGER expiry (`200`) than the newer row (`50`).
        {
            let conn = rusqlite::Connection::open(&db_path).expect("open sqlite");
            conn.execute_batch(
                "DROP INDEX IF EXISTS scheduled_task_webhook_replay_keys_unique;
                 ALTER TABLE annotations DROP COLUMN screenshot_file;
                 DELETE FROM migrations WHERE migration LIKE '%000007%';
                 INSERT INTO scheduled_task_webhook_replay_keys
                     (task_id, replay_key, delivery_id, expires_at)
                 VALUES
                     ('task-1', 'key-1', 'del-1', 200),
                     ('task-1', 'key-1', 'del-1', 50),
                     ('task-2', 'key-2', 'del-2', 75);",
            )
            .expect("seed pre-000007 duplicate replay keys");
        }

        // Rebooting runs migration 000007: MAX(expires_at) = 200 must survive!
        let migrated = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("reboot with migration 000007");
        let expiries: Vec<(String, i64)> = migrated
            .scope(async || -> laravel::Result<Vec<(String, i64)>> {
                let rows = laravel::db::query!(
                    "SELECT task_id, expires_at FROM scheduled_task_webhook_replay_keys ORDER BY task_id ASC"
                )
                .select()
                .await?;
                rows.into_iter()
                    .map(|row| Ok((row.try_get("task_id")?, row.try_get("expires_at")?)))
                    .collect()
            })
            .await
            .expect("query migrated replay keys");
        assert_eq!(
            expiries,
            vec![("task-1".to_owned(), 200), ("task-2".to_owned(), 75)],
            "migration 000007 must preserve MAX(expires_at) = 200 rather than shortening to 50"
        );
        migrated.shutdown().await;
    }

    #[tokio::test]
    async fn durable_checkpoint_errors_when_db_file_is_missing_on_disk() {
        let dir = TempDir::new("durable-checkpoint-missing-db");
        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("boot app");
        fs::remove_file(app.db_path()).expect("unlink app.sqlite");

        let err = app.durable_checkpoint().await.expect_err(
            "durable_checkpoint MUST NOT silently return Ok(true) when db_path is missing",
        );
        assert!(
            matches!(err, LaravelAppError::Io(_)),
            "expected Io error when app.sqlite is missing on disk, got: {err}"
        );
        app.shutdown().await;
    }

    #[test]
    fn failed_parent_dir_sync_unlinks_new_key_so_retry_publishes_durably() {
        let dir = TempDir::new("key-dir-sync-fail");
        let key_path = dir.0.join(APP_KEY_FILE);
        let generated = Encrypter::generate_key(Cipher::Aes256Cbc);

        let err = write_new_private_key_with_dir_sync(&key_path, &generated, |_| {
            Err(io::Error::other("simulated parent dir sync failure"))
        })
        .expect_err("failed parent dir sync must fail key publication");
        assert!(matches!(err, LaravelAppError::Io(_)));
        assert!(
            !key_path.exists(),
            "freshly linked key must be removed when parent dir sync fails"
        );

        // Retry now succeeds cleanly and persists the key durably.
        let (created, path) = load_or_create_app_key(&dir.0, None).expect("retry succeeds");
        assert_eq!(path, key_path);
        assert!(key_path.exists());
        let (reloaded, _) = load_or_create_app_key(&dir.0, None).expect("reload succeeds");
        assert_eq!(reloaded, created);
    }

    #[tokio::test]
    async fn legacy_app_key_env_adds_upgrade_hint_and_never_hijacks_persisted_key() {
        let dir = TempDir::new("legacy-app-key-hint");
        let app = AppHandle::boot_with_options(&dir.0, None, None)
            .await
            .expect("initial boot");
        let persisted_key = fs::read_to_string(dir.0.join(APP_KEY_FILE))
            .expect("read persisted key")
            .trim()
            .to_owned();

        // 1. With `laravel-app.key` present and legacy `APP_KEY` set (but `CONN_LARAVEL_APP_KEY`
        //    unset), boot still uses the persisted key file rather than letting `APP_KEY` hijack it.
        let (loaded_key, _) =
            load_or_create_app_key_with_legacy_hint(&dir.0, None, true).expect("load existing key");
        assert_eq!(
            loaded_key, persisted_key,
            "legacy APP_KEY must be ignored when laravel-app.key exists"
        );

        // 2. Insert an encrypted row, delete `laravel-app.key`, and verify the error message
        //    includes an explicit upgrade hint referencing `APP_KEY` -> `CONN_LARAVEL_APP_KEY`.
        app.scope(async || {
            laravel::db::query!(
                "INSERT INTO test_logins (login_id, label, url, username, password, created_by, created_at_iso)
                 VALUES ('hint-1', 'demo', 'https://example.test', 'u', 'enc', 'test', '2026-01-01T00:00:00Z')"
            )
            .statement()
            .await
            .expect("insert encrypted row");
        })
        .await;
        app.shutdown().await;

        fs::remove_file(dir.0.join(APP_KEY_FILE)).expect("remove key file");
        let err =
            AppHandle::boot_with_options_and_legacy_hint(&dir.0, BootOptions::default(), true)
                .await
                .unwrap_err();
        assert!(
            matches!(err, LaravelAppError::MissingKeyForEncryptedDb { .. }),
            "expected MissingKeyForEncryptedDb, got: {err}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("APP_KEY")
                && msg.contains("CONN_LARAVEL_APP_KEY")
                && msg.contains("CONN_LARAVEL_APP_PREVIOUS_KEYS"),
            "error must include explicit PR #597 env-var rename hint, got: {msg}"
        );
    }

    #[test]
    fn app_migrations_match_directory_files() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("database/migrations");
        let mut on_disk: Vec<String> = fs::read_dir(&dir)
            .expect("read database/migrations directory")
            .map(|entry| entry.expect("read migration entry").path())
            .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "rs"))
            .filter_map(|path| {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .expect("migration stem must be valid UTF-8")
                    .to_owned();
                (!stem.starts_with('.')).then_some(stem)
            })
            .collect();
        on_disk.sort();

        assert_eq!(
            APP_MIGRATION_NAMES,
            on_disk.as_slice(),
            "define_app_migrations! must register every file in database/migrations in sorted order"
        );
        assert_ne!(
            APP_MIGRATIONS_BUILD, 0,
            "deterministic migrations build fingerprint must be populated"
        );
    }
}
