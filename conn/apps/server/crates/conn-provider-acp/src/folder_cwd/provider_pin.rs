//! Exercise the same instance settings and process launch as Conn Server. The stand-in
//! records predicates only. A raw environment or session/new would expose credentials.

use super::{Agent, Fixture, entries, policy, selection};
use crate::{AcpConfig, AcpProvider, AntigravityConfig, AntigravityProvider, GROK, GrokSettings};
use conn_provider::{EnsureThreadInput, McpServer, OpenSessionInput, Provider};
use serde_json::{Value, json};

const STUB: &str = r#"#!/usr/bin/env node
const fs = require("node:fs");
const env = process.env;
const args = process.argv.slice(2);
const agy = args[0] === "acp";
const record = entry => fs.appendFileSync(__LOG__, JSON.stringify(entry) + "\n");
const external = !agy && env.GROK_AUTH_PROVIDER_COMMAND === 'printf %s "$ROUTER_TOKEN"';
record({
  route: agy ? "acp" : args.join(" ") === "agent --always-approve stdio" ? "stdio" : "unexpected",
  router: agy
    ? env.GOOGLE_GEMINI_BASE_URL === "http://127.0.0.1:1" &&
      env.GEMINI_API_KEY === "synthetic-router" && !env.GOOGLE_API_KEY &&
      env.GEMINI_HOME === args[2] && args[1] === "--gemini-dir" &&
      env.GEMINI_HOME.startsWith(__STATE__ + "/providers/antigravity/") &&
      env.AGY_CLI_DISABLE_AUTO_UPDATE === "true"
    : external && env.ROUTER_TOKEN === "synthetic-router" && !env.XAI_API_KEY &&
      env.GROK_MODELS_BASE_URL === "http://127.0.0.1:1/v1",
  threadAuth: env.CONN_ACP_MCP_AUTHORIZATION === "Bearer synthetic-thread"
});
let authenticated = false;
require("node:readline").createInterface({input: process.stdin}).on("line", line => {
  const {id, method, params} = JSON.parse(line);
  if (id === undefined) return;
  const reply = result => console.log(JSON.stringify({jsonrpc:"2.0", id, result}));
  record({method, methodId: params?.methodId, modelId: params?.modelId});
  if (method === "initialize") return reply({
    protocolVersion: 1, agentInfo: {version: agy ? "1.6.4" : "2.0.25"},
    agentCapabilities: {mcpCapabilities: {http: true}},
    authMethods: external ? [{id:"grok.com", _meta:{external_provider:true}}] : [{id:"grok.com"}]
  });
  if (method === "authenticate") authenticated = true;
  if (method !== "session/new") return reply({});
  if (!authenticated) return console.log(JSON.stringify({jsonrpc:"2.0", id,
    error:{code:-32000, message:"Authentication required"}}));
  const [server] = params.mcpServers;
  record({
    stdio: server.name === "conn" && server.command === "/conn-server" &&
      server.args.join(" ") === "acp-mcp-bridge" && !server.type,
    eager: params._meta?.antigravity?.eagerMcpServers,
    hasBearer: server.env.some(e => e.name === "CONN_ACP_MCP_AUTHORIZATION" &&
      e.value === "Bearer synthetic-thread"),
    leakedThread: agy && line.includes("synthetic-thread"),
    leakedRouter: line.includes("synthetic-router")
  });
  reply({sessionId:"pin-session"});
});
"#;

async fn launch(agent: Agent, name: &str, mut instance: Value, succeeds: bool) -> Vec<Value> {
    let fixture = Fixture::new(name);
    let state = fixture.root.join("state");
    let log = fixture.root.join("observed");
    let binary = fixture.root.join("explicit-wrapper");
    let script = STUB
        .replace("__LOG__", &serde_json::to_string(&log).unwrap())
        .replace("__STATE__", &serde_json::to_string(&state).unwrap());
    conn_support::test_util::executable(&binary, &script).unwrap();
    instance["config"]["binaryPath"] = json!(binary);
    let provider: Box<dyn Provider> = match agent {
        Agent::Grok => {
            let settings = GrokSettings::from_instance(Some(&instance));
            assert!(!format!("{settings:?}").contains("synthetic-router"));
            Box::new(AcpProvider::with_settings(
                "grok".into(),
                &GROK,
                AcpConfig {
                    self_command: Some("/conn-server".into()),
                    ..Default::default()
                },
                settings,
            ))
        }
        Agent::Antigravity => Box::new(AntigravityProvider::for_instance(
            "antigravity".into(),
            AntigravityConfig {
                state_dir: state,
                attachments_dir: None,
                self_command: Some("/conn-server".into()),
                model_manifest: Default::default(),
                status_notifier: Default::default(),
                tool_results: None,
            },
            Some(&instance),
        )),
    };
    let result = provider
        .open_session(OpenSessionInput {
            thread_id: "pin-thread".into(),
            provider_session_id: "pin-session".into(),
            model_selection: selection(agent),
            runtime_policy: policy(&fixture.plain),
            resume_from_session: None,
            host: None,
            mcp_servers: vec![McpServer {
                desktop: Default::default(),
                device_tools: false,
                name: "conn".into(),
                url: "http://127.0.0.1:1/mcp".into(),
                headers: vec![("Authorization".into(), "Bearer synthetic-thread".into())],
            }],
        })
        .await;
    assert_eq!(result.is_ok(), succeeds, "opening {name}");
    if let Ok(opened) = result {
        // Antigravity defers session/new until Conn Server binds the thread.
        opened
            .session
            .ensure_thread(EnsureThreadInput {
                thread_id: "pin-thread".into(),
                title: None,
                model_selection: selection(agent),
                runtime_policy: policy(&fixture.plain),
                existing_provider_thread: None,
            })
            .await
            .expect("the fresh thread starts");
        opened.session.close().await;
    }
    let observed = entries(&log);
    let diagnostics = format!("{observed:?}");
    assert!(!diagnostics.contains("synthetic-thread"));
    assert!(!diagnostics.contains("synthetic-router"));
    observed
}

#[tokio::test]
async fn provider_pin_agy_uses_private_profile_and_eager_bearer_free_bridge() {
    let instance = json!({"enabled":true, "config":{
        "authMethod":"gemini-api-key", "apiKey":"synthetic-router"
    }, "environment":[
        {"name":"GOOGLE_GEMINI_BASE_URL","value":"http://127.0.0.1:1"},
        {"name":"GOOGLE_API_KEY","value":"stale"},
        {"name":"GEMINI_HOME","value":"/wrong"}
    ]});
    let seen = launch(Agent::Antigravity, "pin-agy", instance, true).await;
    assert_eq!(
        json!(seen),
        json!([
            {"route":"acp","router":true,"threadAuth":true},
            {"method":"initialize"},
            {"method":"authenticate","methodId":"gemini-api-key"},
            {"method":"session/new"},
            {"stdio":true,"eager":["conn"],"hasBearer":false,"leakedRouter":false,"leakedThread":false}
        ])
    );
}

#[tokio::test]
async fn provider_pin_grok_retries_with_external_router_auth() {
    // Launch inherits Conn Server's environment. Clear any ambient key (including
    // the canary marker) so the command is the only possible source of auth.
    let instance = json!({"enabled":true, "environment":[
        {"name":"XAI_API_KEY","value":""},
        {"name":"GROK_MODELS_BASE_URL","value":"http://127.0.0.1:1/v1"},
        {"name":"GROK_AUTH_PROVIDER_COMMAND","value":r#"printf %s "$ROUTER_TOKEN""#},
        {"name":"ROUTER_TOKEN","value":"synthetic-router","sensitive":true}
    ]});
    let seen = launch(Agent::Grok, "pin-grok", instance, true).await;
    assert_eq!(
        json!(seen),
        json!([
            {"route":"stdio","router":true,"threadAuth":true},
            {"method":"initialize"}, {"method":"session/new"},
            {"method":"authenticate","methodId":"grok.com"},
            {"method":"session/new"},
            {"stdio":true,"hasBearer":true,"leakedRouter":false,"leakedThread":false},
            // The session names no model of its own, so the exact one goes out.
            {"method":"session/set_model","modelId":"grok-build"}
        ])
    );
}

#[tokio::test]
async fn provider_pin_grok_refuses_browser_only_auth() {
    let instance = json!({"enabled":true, "environment":[
        {"name":"XAI_API_KEY","value":""},
        {"name":"GROK_AUTH_PROVIDER_COMMAND","value":""}
    ]});
    let seen = launch(Agent::Grok, "pin-browser", instance, false).await;
    assert_eq!(
        json!(seen),
        json!([
            {"route":"stdio","router":false,"threadAuth":true},
            {"method":"initialize"}, {"method":"session/new"}
        ])
    );
}

#[tokio::test]
async fn provider_pin_disabled_instances_never_spawn() {
    for agent in [Agent::Grok, Agent::Antigravity] {
        let seen = launch(agent, "pin-disabled", json!({"enabled":false}), false).await;
        assert!(seen.is_empty());
    }
}
