//! A test-only extension that proves the extension switch. It has one API route, `GET /api/v1/probe`, and one MCP
//! tool, `probe-ping`. The Gateway registers it only in its tests.

use laravel::http::Json;
use laravel::routing::Router;
use orbit_extension::{Extension, Registry, Tool, ToolResult};
use serde_json::{Value, json};

/// The probe's switch slug.
pub const SLUG: &str = "probe";

#[derive(Debug)]
struct Probe;

impl Extension for Probe {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "A test extension with one route and one MCP tool."
    }

    fn routes(&self, route: &mut Router) {
        route.get("/probe", async || Json(ping()));
    }

    fn tools(&self) -> Vec<Tool> {
        vec![
            Tool::new(
                "probe-ping",
                "Answers with pong.",
                json!({"type": "object", "properties": {}}),
                async |_, _, _| -> ToolResult { Ok(ping()) },
            )
            .read_only(),
        ]
    }
}

fn ping() -> Value {
    json!({"data": {"pong": true}})
}

/// Adds the probe to the Gateway's registry.
pub fn register(registry: &mut Registry) {
    registry.register(Probe);
}
