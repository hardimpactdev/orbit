//! Orbit's extensions: optional Gateway features behind one switch each.
//!
//! An extension lives in its own crate (`crates/ext-<name>`) and implements [`Extension`]. The Gateway composes every
//! extension crate in one place, its registration point, into a [`Registry`]. The registry is the only list of
//! extensions. It holds the switch rules: [`Registry::enable`] refuses while a dependency is off and runs the enable
//! check before the switch turns on; [`Registry::disable`] refuses while an enabled extension depends on the one being
//! turned off, and runs the disable hook after the switch turns off.
//!
//! The switch only shows or hides a feature. Routes and MCP tools always register, so the schema does not depend on
//! the switch, and turning an extension off keeps its data.
//!
//! An extension owns its tables: [`Extension::migrations`] adds them to the Gateway's migrations, which run whatever the
//! switch says. It joins core Projects through two narrow hooks: the Project settings it owns
//! ([`Extension::project_settings`]), shown and changed with the Project while the switch is on, and
//! [`Extension::destroying_project`], which runs before a Project is destroyed whatever the switch says.

use std::fmt;
use std::future::Future;
use std::sync::Arc;

use futures::future::BoxFuture;
use laravel::db::Migrations;
use laravel::routing::Router;
use serde_json::{Map, Value};

/// A refusal with an HTTP status and an error code, such as an enable check that is not met yet. The Gateway renders
/// it as its error envelope, `{"error": {"code", "message", "details"}}`; `details` only when it has them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The HTTP status, such as 409.
    pub status: u16,
    /// The error code, such as `ai_router.disabled`.
    pub code: &'static str,
    /// What went wrong and what to do about it.
    pub message: String,
    /// Fields that say more about the refusal, such as the issues a check found.
    pub details: Option<Value>,
}

impl Refusal {
    /// A refusal with this status, code and message.
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
        }
    }

    /// A 409 refusal: the request conflicts with the current state.
    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(409, code, message)
    }

    /// A 404 refusal: the record does not exist.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, "not_found", message)
    }

    /// A 422 `validation_failed` refusal: the request is malformed.
    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(422, "validation_failed", message)
    }

    /// The refusal with `details` in its envelope.
    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// The error envelope, `{"error": {"code", "message"}}`, with `details` when it has them.
    pub fn body(&self) -> Value {
        let mut error = serde_json::json!({"code": self.code, "message": self.message});
        if let Some(details) = &self.details {
            error["details"] = details.clone();
        }
        serde_json::json!({ "error": error })
    }
}

/// A database failure is a 500 `internal` refusal; the cause goes to the log, never to the caller.
impl From<laravel::Error> for Refusal {
    fn from(err: laravel::Error) -> Self {
        tracing::error!(%err, "database error");
        Self::new(500, "internal", "database error")
    }
}

impl axum::response::IntoResponse for Refusal {
    fn into_response(self) -> axum::response::Response {
        let status = axum::http::StatusCode::from_u16(self.status)
            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        (status, axum::Json(self.body())).into_response()
    }
}

impl laravel::http::IntoResponse for Refusal {
    fn into_response(self) -> laravel::http::Response {
        laravel::http::IntoResponse::into_response(axum::response::IntoResponse::into_response(
            self,
        ))
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Refusal {}

/// What an MCP tool call returns: the API's JSON, or a refusal.
pub type ToolResult = Result<Value, Refusal>;

/// The function an MCP tool runs with its arguments.
pub type ToolCall = Arc<dyn Fn(Value) -> BoxFuture<'static, ToolResult> + Send + Sync>;

/// An MCP tool an extension adds. The Gateway lists it only while the extension is on, and refuses a call while it is
/// off.
#[derive(Clone)]
pub struct Tool {
    /// The tool name, `<family>-<verb>`.
    pub name: &'static str,
    /// What the tool does.
    pub description: &'static str,
    /// The JSON Schema of the tool's arguments.
    pub input_schema: Value,
    /// Whether the tool only reads.
    pub read_only: bool,
    /// Runs the tool.
    pub call: ToolCall,
}

impl fmt::Debug for Tool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tool")
            .field("name", &self.name)
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

impl Tool {
    /// A tool that runs `call` with its arguments.
    pub fn new<F, Fut>(
        name: &'static str,
        description: &'static str,
        input_schema: Value,
        call: F,
    ) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ToolResult> + Send + 'static,
    {
        Self {
            name,
            description,
            input_schema,
            read_only: false,
            call: Arc::new(move |arguments| Box::pin(call(arguments))),
        }
    }

    /// Marks the tool as one that only reads.
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }
}

/// An optional Gateway feature behind one switch.
///
/// The switch rules live in [`Registry`]; an extension only declares itself and its parts.
pub trait Extension: Send + Sync + 'static {
    /// The switch slug, such as `ai-router`.
    fn slug(&self) -> &'static str;

    /// One sentence that describes the extension.
    fn description(&self) -> &'static str;

    /// The slugs of the extensions that must be on before this one.
    fn dependencies(&self) -> &'static [&'static str] {
        &[]
    }

    /// The enable check. It runs before the switch turns on, while the switch is still off, and a refusal leaves the
    /// switch as it was. It runs again when an enabled extension is enabled, so it must be safe to repeat. Setup that
    /// needs fleet resources belongs in the extension's own setup operation, not here.
    fn enable(&self) -> BoxFuture<'_, Result<(), Refusal>> {
        Box::pin(async { Ok(()) })
    }

    /// The disable hook. It runs after the switch turns off and must be safe to repeat. Disabling is not teardown:
    /// the extension's data stays.
    fn disable(&self) -> BoxFuture<'_, Result<(), Refusal>> {
        Box::pin(async { Ok(()) })
    }

    /// Registers the extension's API routes, relative to `/api/v1`. They always register; the Gateway refuses them
    /// with 409 `extension.disabled` while the switch is off.
    fn routes(&self, _route: &mut Router) {}

    /// The extension's MCP tools. They always register; the Gateway hides them while the switch is off.
    fn tools(&self) -> Vec<Tool> {
        Vec::new()
    }

    /// The extension's own migrations. The Gateway adds them to its own and runs them in name order whatever the
    /// switch says, so a migration's name must sort after the core tables it references.
    fn migrations(&self) -> Migrations {
        Migrations::default()
    }

    /// The names of the Project settings this extension owns, such as `task_orchestration`. While the switch is on,
    /// `project:show` shows them and `project:update` takes them; while it is off, `project:update` refuses them with
    /// 409 `extension.disabled`.
    fn project_settings(&self) -> &'static [&'static str] {
        &[]
    }

    /// The values of this extension's Project settings for one Project, by name, defaults included.
    fn show_project_settings(
        &self,
        _project: i64,
    ) -> BoxFuture<'_, Result<Map<String, Value>, Refusal>> {
        Box::pin(async { Ok(Map::new()) })
    }

    /// Checks and stores a change of this extension's Project settings for one Project. `changes` holds only names
    /// from [`Extension::project_settings`]. It runs in the transaction of `project:update`, so a refusal changes
    /// nothing.
    fn update_project_settings(
        &self,
        _project: i64,
        _changes: Map<String, Value>,
    ) -> BoxFuture<'_, Result<(), Refusal>> {
        Box::pin(async { Ok(()) })
    }

    /// Runs before a Project is destroyed, in the same transaction, whatever the switch says: the extension refuses
    /// while it still needs the Project, or removes its own rows of the Project. A refusal keeps the Project.
    fn destroying_project(&self, _project: i64) -> BoxFuture<'_, Result<(), Refusal>> {
        Box::pin(async { Ok(()) })
    }
}

/// Where the switches are stored. The Gateway implements it on its database.
pub trait Switches {
    /// A failure of the store itself.
    type Error;

    /// Whether the extension with this slug is on.
    fn is_enabled(&self, slug: &str) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Turns the extension with this slug on. Turning an enabled extension on changes nothing.
    fn turn_on(&self, slug: &str) -> impl Future<Output = Result<(), Self::Error>> + Send;

    /// Turns the extension with this slug off. Turning a disabled extension off changes nothing.
    fn turn_off(&self, slug: &str) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// Why turning an extension on or off was refused.
#[derive(Debug)]
#[non_exhaustive]
pub enum SwitchError<E> {
    /// No registered extension has this slug.
    Unknown {
        /// The slug asked for.
        extension: String,
    },
    /// A dependency of the extension is off (409 `extension.dependency_disabled`).
    DependencyDisabled {
        /// The extension to enable.
        extension: &'static str,
        /// The dependency that is off.
        dependency: &'static str,
    },
    /// An enabled extension depends on the one to disable (409 `extension.required`).
    Required {
        /// The extension to disable.
        extension: &'static str,
        /// The enabled extension that needs it.
        required_by: &'static str,
    },
    /// The extension's enable check or disable hook refused.
    Hook(Refusal),
    /// The switch store failed.
    Store(E),
}

/// The known extensions, in registration order. The Gateway builds it once at its registration point.
#[derive(Default, Clone)]
pub struct Registry {
    extensions: Vec<Arc<dyn Extension>>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.extensions.iter().map(|e| e.slug()))
            .finish()
    }
}

impl Registry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an extension.
    ///
    /// # Panics
    ///
    /// Panics when another extension already has its slug: the composition is wrong, and the Gateway must not start.
    pub fn register(&mut self, extension: impl Extension) {
        assert!(
            self.find(extension.slug()).is_none(),
            "two extensions have the slug {}",
            extension.slug()
        );
        self.extensions.push(Arc::new(extension));
    }

    /// Every extension, in registration order.
    pub fn iter(&self) -> impl Iterator<Item = &dyn Extension> {
        self.extensions.iter().map(AsRef::as_ref)
    }

    /// The extension with this slug.
    pub fn find(&self, slug: &str) -> Option<&dyn Extension> {
        self.iter().find(|e| e.slug() == slug)
    }

    /// The extension that owns the Project setting with this name.
    pub fn project_setting_owner(&self, name: &str) -> Option<&dyn Extension> {
        self.iter().find(|e| e.project_settings().contains(&name))
    }

    /// The migrations of every extension, for the Gateway to add to its own.
    pub fn migrations(&self) -> Migrations {
        let mut migrations = Migrations::default();
        for extension in self.iter() {
            migrations.add(extension.migrations());
        }
        migrations
    }

    fn known(&self, slug: &str) -> Result<&dyn Extension, SwitchError<std::convert::Infallible>> {
        self.find(slug).ok_or_else(|| SwitchError::Unknown {
            extension: slug.to_owned(),
        })
    }

    /// Turns an extension on: refuses while a dependency is unknown or off, runs the enable check, then turns the
    /// switch on. A refused check leaves the switch as it was.
    ///
    /// # Errors
    ///
    /// [`SwitchError::Unknown`], [`SwitchError::DependencyDisabled`], the check's [`SwitchError::Hook`], or
    /// [`SwitchError::Store`].
    pub async fn enable<S: Switches>(
        &self,
        slug: &str,
        switches: &S,
    ) -> Result<(), SwitchError<S::Error>> {
        let extension = self.known(slug).map_err(widen)?;
        for &dependency in extension.dependencies() {
            let on = match self.find(dependency) {
                Some(_) => switches
                    .is_enabled(dependency)
                    .await
                    .map_err(SwitchError::Store)?,
                None => false,
            };
            if !on {
                return Err(SwitchError::DependencyDisabled {
                    extension: extension.slug(),
                    dependency,
                });
            }
        }
        extension.enable().await.map_err(SwitchError::Hook)?;
        switches
            .turn_on(extension.slug())
            .await
            .map_err(SwitchError::Store)
    }

    /// Turns an extension off: refuses while an enabled extension depends on it, turns the switch off, then runs the
    /// disable hook. The extension's data stays.
    ///
    /// # Errors
    ///
    /// [`SwitchError::Unknown`], [`SwitchError::Required`], the hook's [`SwitchError::Hook`] (the switch is already
    /// off), or [`SwitchError::Store`].
    pub async fn disable<S: Switches>(
        &self,
        slug: &str,
        switches: &S,
    ) -> Result<(), SwitchError<S::Error>> {
        let extension = self.known(slug).map_err(widen)?;
        for dependent in self.iter() {
            if dependent.dependencies().contains(&extension.slug())
                && switches
                    .is_enabled(dependent.slug())
                    .await
                    .map_err(SwitchError::Store)?
            {
                return Err(SwitchError::Required {
                    extension: extension.slug(),
                    required_by: dependent.slug(),
                });
            }
        }
        switches
            .turn_off(extension.slug())
            .await
            .map_err(SwitchError::Store)?;
        extension.disable().await.map_err(SwitchError::Hook)
    }
}

fn widen<E>(error: SwitchError<std::convert::Infallible>) -> SwitchError<E> {
    match error {
        SwitchError::Unknown { extension } => SwitchError::Unknown { extension },
        SwitchError::DependencyDisabled {
            extension,
            dependency,
        } => SwitchError::DependencyDisabled {
            extension,
            dependency,
        },
        SwitchError::Required {
            extension,
            required_by,
        } => SwitchError::Required {
            extension,
            required_by,
        },
        SwitchError::Hook(refusal) => SwitchError::Hook(refusal),
        SwitchError::Store(never) => match never {},
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Default)]
    struct Memory(Mutex<BTreeSet<String>>);

    impl Switches for Memory {
        type Error = std::convert::Infallible;

        fn is_enabled(&self, slug: &str) -> impl Future<Output = Result<bool, Self::Error>> {
            std::future::ready(Ok(self.0.lock().expect("not poisoned").contains(slug)))
        }

        fn turn_on(&self, slug: &str) -> impl Future<Output = Result<(), Self::Error>> {
            self.0.lock().expect("not poisoned").insert(slug.to_owned());
            std::future::ready(Ok(()))
        }

        fn turn_off(&self, slug: &str) -> impl Future<Output = Result<(), Self::Error>> {
            self.0.lock().expect("not poisoned").remove(slug);
            std::future::ready(Ok(()))
        }
    }

    impl Memory {
        fn on(&self, slug: &str) -> bool {
            self.0.lock().expect("not poisoned").contains(slug)
        }
    }

    struct Fake {
        slug: &'static str,
        dependencies: &'static [&'static str],
        check: Option<Refusal>,
        disabled: Arc<AtomicUsize>,
    }

    impl Fake {
        fn new(slug: &'static str, dependencies: &'static [&'static str]) -> Self {
            Self {
                slug,
                dependencies,
                check: None,
                disabled: Arc::default(),
            }
        }
    }

    impl Extension for Fake {
        fn slug(&self) -> &'static str {
            self.slug
        }

        fn description(&self) -> &'static str {
            "A fake."
        }

        fn dependencies(&self) -> &'static [&'static str] {
            self.dependencies
        }

        fn enable(&self) -> BoxFuture<'_, Result<(), Refusal>> {
            let check = self.check.clone();
            Box::pin(async move { check.map_or(Ok(()), Err) })
        }

        fn disable(&self) -> BoxFuture<'_, Result<(), Refusal>> {
            self.disabled.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    fn registry() -> Registry {
        let mut registry = Registry::new();
        registry.register(Fake::new("router", &[]));
        registry.register(Fake::new("tasks", &["router"]));
        registry.register(Fake::new("orphan", &["missing"]));
        registry
    }

    #[tokio::test]
    async fn enabling_refuses_while_a_dependency_is_off() {
        let (registry, switches) = (registry(), Memory::default());
        let refused = registry.enable("tasks", &switches).await;
        assert!(matches!(
            refused,
            Err(SwitchError::DependencyDisabled {
                extension: "tasks",
                dependency: "router"
            })
        ));
        assert!(!switches.on("tasks"));
        registry.enable("router", &switches).await.unwrap();
        registry.enable("tasks", &switches).await.unwrap();
        assert!(switches.on("tasks"));
    }

    #[tokio::test]
    async fn an_unknown_dependency_counts_as_off() {
        let refused = registry().enable("orphan", &Memory::default()).await;
        assert!(matches!(
            refused,
            Err(SwitchError::DependencyDisabled {
                dependency: "missing",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn a_refused_enable_check_leaves_the_switch_off() {
        let mut registry = Registry::new();
        let mut checked = Fake::new("checked", &[]);
        checked.check = Some(Refusal::conflict("checked.not_ready", "set it up first"));
        registry.register(checked);
        let switches = Memory::default();
        let refused = registry.enable("checked", &switches).await;
        assert!(
            matches!(refused, Err(SwitchError::Hook(ref r)) if r.code == "checked.not_ready"),
            "{refused:?}"
        );
        assert!(!switches.on("checked"));
    }

    #[tokio::test]
    async fn disabling_refuses_while_an_enabled_extension_depends_on_it() {
        let (registry, switches) = (registry(), Memory::default());
        registry.enable("router", &switches).await.unwrap();
        registry.enable("tasks", &switches).await.unwrap();
        let refused = registry.disable("router", &switches).await;
        assert!(matches!(
            refused,
            Err(SwitchError::Required {
                extension: "router",
                required_by: "tasks"
            })
        ));
        assert!(switches.on("router"));
        registry.disable("tasks", &switches).await.unwrap();
        registry.disable("router", &switches).await.unwrap();
        assert!(!switches.on("router"));
    }

    #[tokio::test]
    async fn the_disable_hook_runs_after_the_switch_turns_off() {
        let mut registry = Registry::new();
        let fake = Fake::new("hooked", &[]);
        let disabled = Arc::clone(&fake.disabled);
        registry.register(fake);
        let switches = Memory::default();
        registry.enable("hooked", &switches).await.unwrap();
        registry.disable("hooked", &switches).await.unwrap();
        assert_eq!(disabled.load(Ordering::SeqCst), 1);
        assert!(!switches.on("hooked"));
    }

    #[tokio::test]
    async fn enable_and_disable_repeat_safely() {
        let (registry, switches) = (registry(), Memory::default());
        registry.enable("router", &switches).await.unwrap();
        registry.enable("router", &switches).await.unwrap();
        assert!(switches.on("router"));
        registry.disable("router", &switches).await.unwrap();
        registry.disable("router", &switches).await.unwrap();
        assert!(!switches.on("router"));
    }

    #[tokio::test]
    async fn an_unknown_slug_is_refused() {
        assert!(matches!(
            registry().enable("nope", &Memory::default()).await,
            Err(SwitchError::Unknown { .. })
        ));
        assert!(matches!(
            registry().disable("nope", &Memory::default()).await,
            Err(SwitchError::Unknown { .. })
        ));
    }

    struct Settings;

    impl Extension for Settings {
        fn slug(&self) -> &'static str {
            "settings"
        }

        fn description(&self) -> &'static str {
            "Owns one Project setting."
        }

        fn project_settings(&self) -> &'static [&'static str] {
            &["flow"]
        }
    }

    #[test]
    fn a_project_setting_belongs_to_the_extension_that_names_it() {
        let mut registry = registry();
        registry.register(Settings);
        assert_eq!(
            registry.project_setting_owner("flow").map(Extension::slug),
            Some("settings")
        );
        assert!(registry.project_setting_owner("name").is_none());
    }

    #[test]
    fn a_refusal_shows_its_details_only_when_it_has_them() {
        let plain = Refusal::conflict("x.busy", "busy");
        assert_eq!(
            plain.body(),
            serde_json::json!({"error": {"code": "x.busy", "message": "busy"}})
        );
        let detailed =
            Refusal::validation("bad").with_details(serde_json::json!({"issues": ["a"]}));
        assert_eq!(detailed.status, 422);
        assert_eq!(detailed.body()["error"]["details"]["issues"][0], "a");
    }

    #[test]
    #[should_panic(expected = "two extensions have the slug router")]
    fn two_extensions_cannot_share_a_slug() {
        let mut registry = registry();
        registry.register(Fake::new("router", &[]));
    }
}
