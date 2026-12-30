//! Named HTTP registration shared by Hub and its extensions.

use std::fmt;

use axum::http::Method;
use laravel::{
    http::IntoMiddleware,
    routing::{Handler, Route, Router},
};
use serde_json::Value;

/// How a named route's MCP arguments map to an HTTP request.
#[derive(Debug)]
pub struct ToolInput {
    /// MCP argument names for the route's path parameters.
    pub path: &'static [&'static str],
    /// MCP argument names for query parameters.
    pub query: &'static [&'static str],
    /// MCP-to-HTTP field aliases, if the route takes a JSON body.
    pub body: Option<&'static [(&'static str, &'static str)]>,
    /// The JSON Schema advertised to MCP clients.
    pub schema: fn() -> Value,
}

/// Which calls of an operation leave an Activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Recorded {
    /// Each one. Of the successful reads only a sample.
    Every,
    /// The refused and the failed ones.
    Failures,
    /// None.
    Nothing,
}

/// One API operation: its name (`node:list`), method and full path. The MCP tools are these, one each.
#[derive(Debug)]
pub struct Operation {
    /// The operation name from the API contract.
    pub name: &'static str,
    /// The registered HTTP method.
    pub method: Method,
    /// The full route template, including its prefix.
    pub path: String,
    /// Whether the operation is an MCP tool. An operation that takes a secret no transcript may hold is HTTP only.
    pub tool: bool,
    /// The extension switch that governs this route, when it belongs to an extension.
    pub extension: Option<&'static str>,
    /// Whether an extension route admits any authenticated peer to its handler's own access check.
    pub peer: bool,
    /// Which of its calls are recorded as API Activity.
    pub activity: Recorded,
    /// Input supplied by the extension until the route is documented in `OpenAPI`.
    pub tool_input: Option<ToolInput>,
}

/// Registers an API route under its operation name. Each family's `routes` takes this instead of the bare router, so
/// no route exists without a name and the MCP tools come from the same table as the HTTP API.
pub struct Api<'a> {
    prefix: &'a str,
    extension: Option<&'static str>,
    route: &'a mut Router,
    operations: &'a mut Vec<Operation>,
}

impl fmt::Debug for Api<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Api")
            .field("prefix", &self.prefix)
            .field("extension", &self.extension)
            .finish_non_exhaustive()
    }
}

impl Operation {
    /// Whether this route records API Activity at all.
    #[must_use]
    pub fn audit(&self) -> bool {
        self.activity != Recorded::Nothing
    }
}

impl<'a> Api<'a> {
    /// Registers routes under the prefix already applied to the HTTP router.
    pub fn new(route: &'a mut Router, operations: &'a mut Vec<Operation>, prefix: &'a str) -> Self {
        Self {
            route,
            operations,
            prefix,
            extension: None,
        }
    }

    /// Registers routes governed by an extension's switch and its HTTP admission middleware.
    pub fn extension(
        &mut self,
        slug: &'static str,
        middleware: impl IntoMiddleware,
        register: impl FnOnce(&mut Api<'_>),
    ) {
        self.route.middleware(middleware).group(|route| {
            register(&mut Api {
                route,
                operations: self.operations,
                prefix: self.prefix,
                extension: Some(slug),
            });
        });
    }

    /// Registers a named GET operation.
    #[track_caller]
    pub fn get<H: Handler<T>, T: 'static>(
        &mut self,
        name: &'static str,
        uri: &str,
        handler: H,
    ) -> &mut Route {
        self.record(name, Method::GET, uri);
        self.route.get(uri, handler)
    }

    /// Registers a named POST operation.
    #[track_caller]
    pub fn post<H: Handler<T>, T: 'static>(
        &mut self,
        name: &'static str,
        uri: &str,
        handler: H,
    ) -> &mut Route {
        self.record(name, Method::POST, uri);
        self.route.post(uri, handler)
    }

    /// Registers a named PUT operation.
    #[track_caller]
    pub fn put<H: Handler<T>, T: 'static>(
        &mut self,
        name: &'static str,
        uri: &str,
        handler: H,
    ) -> &mut Route {
        self.record(name, Method::PUT, uri);
        self.route.put(uri, handler)
    }

    /// Registers a named PATCH operation.
    #[track_caller]
    pub fn patch<H: Handler<T>, T: 'static>(
        &mut self,
        name: &'static str,
        uri: &str,
        handler: H,
    ) -> &mut Route {
        self.record(name, Method::PATCH, uri);
        self.route.patch(uri, handler)
    }

    /// Registers a named DELETE operation.
    #[track_caller]
    pub fn delete<H: Handler<T>, T: 'static>(
        &mut self,
        name: &'static str,
        uri: &str,
        handler: H,
    ) -> &mut Route {
        self.record(name, Method::DELETE, uri);
        self.route.delete(uri, handler)
    }

    /// Registers an operation defined in `orbit-hub-shared-operations`: its name, method and route come from `defined`,
    /// so the Hub answers the route the shared contract describes. Whether it is an MCP tool stays the Hub's
    /// choice ([`Api::http_only`]); the Hub's tests check that choice against `defined.auth`.
    ///
    /// # Panics
    ///
    /// When this registry's prefix and the definition's route do not make the definition's full path.
    #[track_caller]
    pub fn defined<H: Handler<T>, T: 'static>(
        &mut self,
        defined: &'static orbit_hub_shared_operations::Operation,
        handler: H,
    ) -> &mut Route {
        let uri = defined.route();
        assert_eq!(
            format!("{}{uri}", self.prefix),
            defined.path,
            "{} is registered under its defined path",
            defined.name
        );
        let (name, method) = (defined.name, http_method(defined.method));
        self.record(name, method, uri);
        match defined.method {
            orbit_hub_shared_operations::Method::Get => self.route.get(uri, handler),
            orbit_hub_shared_operations::Method::Post => self.route.post(uri, handler),
            orbit_hub_shared_operations::Method::Put => self.route.put(uri, handler),
            orbit_hub_shared_operations::Method::Patch => self.route.patch(uri, handler),
            orbit_hub_shared_operations::Method::Delete => self.route.delete(uri, handler),
        }
    }

    /// Keeps the operation `name` off MCP: it stays an HTTP route, with no tool.
    ///
    /// # Panics
    ///
    /// When no operation of that name is registered yet.
    pub fn http_only(&mut self, name: &str) {
        let operation = self
            .operations
            .iter_mut()
            .find(|op| op.name == name)
            .unwrap_or_else(|| panic!("no operation {name} to keep off MCP"));
        operation.tool = false;
    }

    /// Leaves successful calls of the read `name` out of the Activity, for one that may write nothing or that reads the Activity
    /// itself. Refusals and failures are recorded as those of any other route.
    ///
    /// # Panics
    ///
    /// When no GET operation of that name is registered yet.
    pub fn quiet_read(&mut self, name: &str) {
        let operation = self
            .operations
            .iter_mut()
            .find(|op| op.name == name && op.method == Method::GET)
            .unwrap_or_else(|| panic!("no read {name} to keep out of the Activity"));
        operation.activity = Recorded::Failures;
    }

    /// Registers an HTTP-only extension read whose handler checks the authenticated peer's access.
    ///
    /// # Panics
    ///
    /// Panics if called outside an extension's routes.
    #[track_caller]
    pub fn peer_get<H: Handler<T>, T: 'static>(
        &mut self,
        name: &'static str,
        uri: &str,
        handler: H,
    ) {
        assert!(
            self.extension.is_some(),
            "peer_get requires an extension switch"
        );
        self.record(name, Method::GET, uri);
        let operation = self.operations.last_mut().expect("just registered");
        operation.tool = false;
        operation.peer = true;
        self.route.get(uri, handler);
    }

    /// Registers an authorization check for an inbound private Route and exposes it as an MCP read.
    /// The handler applies its own peer access check. Per-request proxy checks do not record Activity.
    ///
    /// # Panics
    ///
    /// Panics if called outside an extension's routes.
    #[track_caller]
    pub fn private_route_authorization<H: Handler<T>, T: 'static>(
        &mut self,
        name: &'static str,
        uri: &str,
        handler: H,
    ) {
        assert!(
            self.extension.is_some(),
            "private Route authorization requires an extension switch"
        );
        self.record(name, Method::GET, uri);
        let operation = self.operations.last_mut().expect("just registered");
        operation.peer = true;
        operation.activity = Recorded::Nothing;
        self.route.get(uri, handler);
    }

    /// Supplies the MCP input for a registered operation ahead of its `OpenAPI` documentation.
    ///
    /// # Panics
    ///
    /// When no operation of that name is registered yet.
    #[track_caller]
    pub fn tool_input(&mut self, name: &str, input: ToolInput) {
        let operation = self
            .operations
            .iter_mut()
            .find(|op| op.name == name)
            .unwrap_or_else(|| panic!("no operation {name} to give MCP input"));
        operation.tool_input = Some(input);
    }

    fn record(&mut self, name: &'static str, method: Method, uri: &str) {
        self.operations.push(Operation {
            name,
            method,
            path: format!("{}{uri}", self.prefix),
            tool: true,
            extension: self.extension,
            peer: false,
            activity: Recorded::Every,
            tool_input: None,
        });
    }
}

/// The HTTP method of a defined operation.
fn http_method(method: orbit_hub_shared_operations::Method) -> Method {
    match method {
        orbit_hub_shared_operations::Method::Get => Method::GET,
        orbit_hub_shared_operations::Method::Post => Method::POST,
        orbit_hub_shared_operations::Method::Put => Method::PUT,
        orbit_hub_shared_operations::Method::Patch => Method::PATCH,
        orbit_hub_shared_operations::Method::Delete => Method::DELETE,
    }
}
