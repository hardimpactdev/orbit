//! The exporter against the checked-in `docs/openapi.json`: the document is its output, owned slots
//! have one author, and the derived schemas say what the wire types read and write.
#![allow(clippy::expect_used, reason = "test fixtures")]

use orbit_hub_openapi::{
    ExportError, Fixtures, HTTP_ONLY, assemble, components, fragment, operations, to_bytes,
};
use orbit_hub_operations::{
    InstanceResolution, KernelObservation, ProjectDestination, RemoteControlToken,
    instance_resolve as resolve, node_devices_token as node_devices,
    node_remote_control_token as node_token, project_destination_resolve as destination,
    remote_control_token as remote_control,
};
use orbit_hub_shared_operations::{
    Access, Auth, Body, ConnMe, ErrorBody, HeldSession, Method, Operation, OperationRecord,
    Response, Schema, TaskTarget, conn_environment_session as session, conn_me,
    instance_wake as wake, operation_show as show,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const DOCUMENT: &[u8] = include_bytes!("../../../docs/openapi.json");
const SESSION_FIXTURE: &str = include_str!("../../conn-session.json");
const SESSION_PATH: &str = "/paths/~1api~1v1~1conn~1environments~1{environment}~1session/get";
const SHOW_PATH: &str = "/paths/~1api~1v1~1operations~1{id}/get";
const WAKE_PATH: &str = "/paths/~1api~1v1~1instances~1{instance}~1wake/post";
const ME_PATH: &str = "/paths/~1api~1v1~1conn~1me/get";
const ME_PROFILE_PATH: &str = "/paths/~1api~1v1~1conn~1me~1profile/put";

fn fixtures() -> Fixtures {
    Fixtures::from_values([(
        "conn-session.json".to_owned(),
        serde_json::from_str(SESSION_FIXTURE).expect("fixture"),
    )])
}

fn document() -> Value {
    serde_json::from_slice(DOCUMENT).expect("docs/openapi.json")
}

fn assemble_value(doc: &Value) -> Result<orbit_hub_openapi::Assembly, ExportError> {
    assemble(&to_bytes(doc), &operations(), &fixtures())
}

#[test]
fn the_writer_keeps_the_documents_bytes() {
    assert!(
        to_bytes(&document()) == DOCUMENT,
        "parse and write is the identity"
    );
}

/// `--check` in-process: the checked-in document is the exporter's output, and a second run
/// writes the same bytes.
#[test]
fn the_checked_in_document_is_the_exporters_output() {
    let once = assemble(DOCUMENT, &operations(), &fixtures()).expect("assembles");
    assert_eq!(once.drift, Vec::<String>::new());
    assert!(once.to_bytes() == DOCUMENT, "same bytes");
    let twice = assemble(&once.to_bytes(), &operations(), &fixtures()).expect("again");
    assert!(twice.to_bytes() == once.to_bytes(), "deterministic");
}

/// A hand edit inside an owned slot is drift: it is reported and the write replaces it. A hand
/// edit anywhere else is the document's own and stays.
#[test]
fn owned_slots_have_one_author() {
    let mut doc = document();
    doc["components"]["schemas"]["Operation"]["properties"]["created_at"] =
        json!({ "type": "integer" });
    doc["components"]["schemas"]["Task"]["properties"]
        .as_object_mut()
        .expect("task properties")
        .shift_remove("hub");
    doc.pointer_mut(SESSION_PATH).expect("session")["summary"] = json!("edited");
    doc.pointer_mut(SHOW_PATH)
        .and_then(Value::as_object_mut)
        .expect("show")
        .shift_remove(HTTP_ONLY);
    let assembly = assemble_value(&doc).expect("assembles");
    assert_eq!(
        assembly.drift,
        [
            format!("+{SHOW_PATH}/{HTTP_ONLY}"),
            format!("~{SESSION_PATH}/summary"),
            "~/components/schemas/Operation/properties/created_at/type".into(),
            "+/components/schemas/Operation/properties/created_at/format".into(),
            "+/components/schemas/Operation/properties/created_at/description".into(),
            "+/components/schemas/Task/properties/hub".into(),
        ]
    );
    assert!(assembly.to_bytes() == DOCUMENT, "the write restores them");

    let mut doc = document();
    doc["paths"]["/api/v1/operations"]["get"]["summary"] = json!("edited by hand");
    doc["components"]["schemas"]["Node"]["description"] = json!("edited by hand");
    let assembly = assemble_value(&doc).expect("assembles");
    assert!(assembly.drift.is_empty(), "{:?}", assembly.drift);
    assert!(assembly.to_bytes() == to_bytes(&doc));
}

#[test]
fn missing_duplicate_and_leftover_routes_are_refused() {
    // Two definitions of one slot.
    let twice: [&Operation; 2] = [&show::OPERATION, &show::OPERATION];
    let err = assemble(DOCUMENT, &twice, &fixtures()).expect_err("twice");
    assert_eq!(
        err,
        ExportError::DuplicateDefinition("GET /api/v1/operations/{id}".into())
    );
    // An owned operationId held at another slot.
    let mut doc = document();
    doc["paths"]["/api/v1/operations"]["get"]["operationId"] = json!("operation-show");
    assert_eq!(
        assemble_value(&doc).expect_err("elsewhere"),
        ExportError::SecondOwner {
            operation_id: "operation-show",
            at: "/paths/~1api~1v1~1operations/get".into()
        }
    );
    // No path for a definition.
    let mut doc = document();
    doc["paths"]
        .as_object_mut()
        .expect("paths")
        .shift_remove("/api/v1/operations/{id}");
    assert_eq!(
        assemble_value(&doc).expect_err("no slot"),
        ExportError::NoSlot {
            operation_id: "operation-show",
            path: "/api/v1/operations/{id}"
        }
    );
    // A definition removed from Rust leaves its last output behind.
    let without_show = [
        &session::OPERATION,
        &wake::OPERATION,
        &conn_me::OPERATION,
        &resolve::OPERATION,
        &destination::OPERATION,
        &remote_control::OPERATION,
        &node_token::OPERATION,
    ];
    let err = assemble(DOCUMENT, &without_show, &fixtures()).expect_err("orphan");
    assert_eq!(err, ExportError::Orphan(SHOW_PATH.into()));
    // A path item nobody fills.
    let mut doc = document();
    doc["paths"]["/api/v1/unowned"] = json!({});
    assert_eq!(
        assemble_value(&doc).expect_err("unowned"),
        ExportError::Unowned("/api/v1/unowned".into())
    );
}

#[test]
fn references_resolve_and_bodies_are_derived() {
    // A derived component needs its slot, so a renamed type cannot add a second copy.
    let mut doc = document();
    doc["components"]["schemas"]
        .as_object_mut()
        .expect("schemas")
        .shift_remove("ConnHeldSession");
    assert_eq!(
        assemble_value(&doc).expect_err("no component slot"),
        ExportError::Component(
            "components/schemas/ConnHeldSession is derived but the document has no slot for it"
                .into()
        )
    );
    // Shared parameters and answers stay the document's and must match.
    let mut doc = document();
    doc["components"]["parameters"]["ConnEnvironmentId"]["name"] = json!("env");
    assert!(matches!(
        assemble_value(&doc),
        Err(ExportError::Component(_))
    ));
    let mut doc = document();
    doc["components"]["responses"]["Forbidden"]["description"] = json!("Forbidden.");
    assert!(matches!(
        assemble_value(&doc),
        Err(ExportError::Response(_))
    ));
    // Any $ref in the document, owned or not, must resolve.
    let mut doc = document();
    doc["components"]["responses"]
        .as_object_mut()
        .expect("responses")
        .shift_remove("HubReleaseAutomation");
    assert_eq!(
        assemble_value(&doc).expect_err("dangling"),
        ExportError::Component(
            "$ref #/components/responses/HubReleaseAutomation does not resolve".into()
        )
    );
    // An owned operation's shared answer must exist.
    let mut doc = document();
    doc["components"]["responses"]
        .as_object_mut()
        .expect("responses")
        .shift_remove("ValidationFailed");
    assert_eq!(
        assemble_value(&doc).expect_err("missing"),
        ExportError::Component("components/responses/ValidationFailed is missing".into())
    );
    // A body may only name a derived schema: its shape has one author.
    const HAND_WRITTEN: Operation = Operation {
        responses: &[Response {
            status: 200,
            body: Body::Json {
                description: "A node.",
                schema: Schema::Data("Node"),
                examples: &[],
            },
            codes: &[],
            headers: &[],
        }],
        ..show::OPERATION
    };
    let derived = components();
    assert_eq!(
        fragment(&HAND_WRITTEN, &document(), &derived, &fixtures()).expect_err("hand-written"),
        ExportError::Component("components/schemas/Node is not derived from a wire type".into())
    );
}

#[test]
fn http_only_is_explicit_on_every_derived_operation() {
    let doc = document();
    for op in operations() {
        let at = format!(
            "/paths/{}/{}",
            op.path.replace('/', "~1"),
            op.method.openapi_key()
        );
        assert_eq!(
            doc.pointer(&at).and_then(|o| o.get(HTTP_ONLY)),
            Some(&Value::Bool(op.auth.http_only)),
            "{at}"
        );
    }
    let auth = [
        session::OPERATION.auth,
        show::OPERATION.auth,
        wake::OPERATION.auth,
        conn_me::OPERATION.auth,
        resolve::OPERATION.auth,
        destination::OPERATION.auth,
        remote_control::OPERATION.auth,
    ];
    assert_eq!(
        auth,
        [
            Auth {
                access: Access::ServingNodeGrant,
                http_only: true
            },
            Auth {
                access: Access::WireGuardPeer,
                http_only: false
            },
            Auth {
                access: Access::ServingNodeGrant,
                http_only: false
            },
            Auth {
                access: Access::AnyNodeGrant,
                http_only: false
            },
            Auth {
                access: Access::AnyNodeGrant,
                http_only: false
            },
            Auth {
                access: Access::AnyNodeGrant,
                http_only: false
            },
            Auth {
                access: Access::ServingNodeGrant,
                http_only: true
            }
        ],
        "access unchanged"
    );
    // The held session's 200 is no-store, and its 403 names the admission middleware's codes.
    let held = doc
        .pointer(&format!(
            "{SESSION_PATH}/responses/200/headers/Cache-Control/schema"
        ))
        .expect("header");
    assert_eq!(held, &json!({ "type": "string", "const": "no-store" }));
    assert_eq!(
        doc.pointer(&format!("{SESSION_PATH}/responses/403")),
        Some(&json!({ "$ref": "#/components/responses/Forbidden" }))
    );
    assert_eq!(session::OPERATION.method, Method::Get);
}

/// Each property a derived schema lists is required exactly when the wire type refuses a body
/// without it, may be `null` exactly when the type reads `null`, and an unknown field is read and
/// ignored (no schema closes `additionalProperties`).
fn agrees<T: DeserializeOwned>(name: &str, sample: &Value) {
    let derived = components();
    let schema = &derived[name];
    let required: Vec<&str> = schema["required"]
        .as_array()
        .expect("required")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let properties = schema["properties"].as_object().expect("properties");
    let sample_keys: Vec<&String> = sample.as_object().expect("sample").keys().collect();
    assert_eq!(
        properties.keys().collect::<Vec<_>>(),
        sample_keys,
        "{name}: every field, in wire order"
    );
    for (field, property) in properties {
        let mut without = sample.clone();
        without.as_object_mut().expect("object").shift_remove(field);
        assert_eq!(
            serde_json::from_value::<T>(without).is_err(),
            required.contains(&field.as_str()),
            "{name}.{field}: required in the schema exactly when the type needs it"
        );
        let nullable = property["type"]
            .as_array()
            .is_some_and(|t| t.contains(&json!("null")));
        let mut null = sample.clone();
        null[field] = Value::Null;
        if nullable {
            serde_json::from_value::<T>(null)
                .unwrap_or_else(|e| panic!("{name}.{field}: the schema allows null: {e}"));
        }
    }
    assert!(schema.get("additionalProperties").is_none(), "{name}");
    let mut extra = sample.clone();
    extra["added_later"] = json!(1);
    serde_json::from_value::<T>(extra).unwrap_or_else(|e| panic!("{name}: unknown field: {e}"));
}

#[test]
fn derived_schemas_agree_with_the_wire_types() {
    let fixture: Value = serde_json::from_str(SESSION_FIXTURE).expect("fixture");
    agrees::<HeldSession>("ConnHeldSession", &fixture["held"]["answer"]["data"]);
    let task = json!({ "type": "task", "id": 1684, "name": "ABC-12", "title": "t" });
    agrees::<TaskTarget>("TaskTarget", &task);
    let mut about_a_task = fixture["succeeded"]["answer"]["data"].clone();
    about_a_task["target"] = task;
    agrees::<OperationRecord>("Operation", &about_a_task);
    let refusal = json!({ "error": { "code": "c", "message": "m", "details": { "k": 1 } } });
    agrees::<ErrorBody>("ErrorResponse", &refusal);
    let me: Value = serde_json::from_str(include_str!("../../conn-me.json")).expect("conn-me.json");
    agrees::<ConnMe>("ConnMe", &me["bound"]["data"]);
    agrees::<InstanceResolution>("InstanceResolution", &json!({ "instance_id": 263 }));
    agrees::<ProjectDestination>(
        "ProjectDestination",
        &json!({ "project_id": 12, "project_slug": "ludix", "instance_id": 263, "effective_root": "public" }),
    );
    agrees::<RemoteControlToken>(
        "RemoteControlToken",
        &json!({ "token": "eyJ2IjoxfQ.c2ln", "expires_at": 1766000060, "url": "http://10.44.0.20:3801" }),
    );
    let derived = components();
    let names: Vec<&String> = derived.keys().collect();
    assert_eq!(
        names,
        [
            "ConnHeldSession",
            "OperationEnvelope",
            "Operation",
            "OperationStatus",
            "TaskTarget",
            "ErrorResponse",
            "ConnMe",
            "InstanceResolution",
            "ProjectDestination",
            "RemoteControlToken",
            "KernelObservation",
            "TimeObservation",
            "TimeSourceKind",
            "ObservedUdpEndpoint",
            "DnsObservation",
            "WireGuardHealth",
            "HealthStatus",
            "HealthReason",
            "WireGuardInterfaceState",
            "WireGuardPeerHealth",
            "WireGuardPeerPath",
            "BrokerHealth",
            "BrokerConnectionState",
            "DnsResolutionHealth",
            "DnsProbeHealth",
            "DnsResolverSource",
            "DnsProbeOutcome",
            "PrivateRouteHealth",
            "NodeRemoteControlStatus",
            "NodeRemoteControlTerminalStatus",
            "NodeDevices",
            "DevicePlatformStatus",
            "DeviceToken",
            "AgentDeviceNodes",
            "AgentDeviceNode"
        ]
    );
    // A required field the Hub writes as null keeps null in its type.
    assert_eq!(
        derived["ConnHeldSession"]["properties"]["expires_at"]["type"],
        json!(["string", "null"])
    );
    // An optional field is never sent as null.
    assert_eq!(
        derived["Operation"]["properties"]["progress"]["type"],
        json!("array")
    );
    assert_eq!(
        derived["ErrorResponse"]["properties"]["error"]["properties"]["details"]["type"],
        json!("object")
    );
}

#[test]
fn node_and_receipt_share_an_optional_nullable_kernel() {
    let doc = document();
    let schemas = &doc["components"]["schemas"];
    for name in ["Node", "NodeMaintenanceReceipt"] {
        let parent = &schemas[name];
        assert!(
            !parent["required"]
                .as_array()
                .expect("required")
                .contains(&json!("kernel"))
        );
        assert_eq!(
            parent["properties"]["kernel"]["oneOf"],
            json!([{"$ref": "#/components/schemas/KernelObservation"}, {"type": "null"}]),
            "{name}"
        );
    }
    let node = &schemas["Node"];
    for (field, schema_name) in [("time", "TimeObservation"), ("dns", "DnsObservation")] {
        assert!(
            !node["required"]
                .as_array()
                .expect("required")
                .contains(&json!(field)),
            "Node.{field} must stay optional"
        );
        assert_eq!(
            node["properties"][field]["oneOf"],
            json!([{"$ref": format!("#/components/schemas/{schema_name}")}, {"type": "null"}]),
            "Node.{field}"
        );
    }
}

/// A node reads the Hub's origin from both whoami answers when the Hub has one, and its seed under both names only where the
/// Hub issues it. An app built before either decodes the same required members as before.
#[test]
fn the_hub_url_and_the_node_seed_are_additive_and_a_seed_is_only_in_credentials() {
    let doc = document();
    let answer = |path: &str, method: &str| {
        doc["paths"][path][method]["responses"]["200"]["content"]["application/json"]["schema"]
            .clone()
    };
    let who = answer("/api/v1/nodes/whoami", "get");
    let enrolled = answer("/api/v1/nodes/whoami/enroll", "post");
    for schema in [&who, &enrolled] {
        let data = &schema["properties"]["data"];
        assert_eq!(data["properties"]["hub_url"]["type"], "string");
        let required = data["required"].as_array().expect("required");
        assert!(!required.contains(&json!("hub_url")));
        assert!(required.contains(&json!("nats_url")));
        assert!(!data.to_string().contains("_seed\""));
    }
    assert!(who["properties"].get("credentials").is_none());

    let schemas = &doc["components"]["schemas"];
    let credentials = &schemas["NodeCredentials"];
    assert_eq!(credentials["required"], json!(["nats_seed", "node_seed"]));
    let members = credentials["properties"].as_object().expect("properties");
    assert_eq!(members.len(), 2);
    let rekeyed = answer("/api/v1/nodes/{node}/credentials", "post");
    for schema in [&enrolled, &rekeyed] {
        assert_eq!(
            schema["properties"]["credentials"]["$ref"],
            "#/components/schemas/NodeCredentials"
        );
    }

    let node = &schemas["Node"];
    for absent in ["hub_url", "nats_seed", "node_seed"] {
        assert!(node["properties"].get(absent).is_none(), "Node.{absent}");
    }
    assert_eq!(
        node["properties"]["transport"]["enum"],
        json!(["bus", "nats", null])
    );
    let required = node["required"].as_array().expect("required");
    assert!(!required.contains(&json!("transport")));
}

/// Only a caller who can connect gets `rex_url`, and only a node that reported gets a status, so both stay optional.
#[test]
fn node_terminal_status_and_url_are_optional() {
    let doc = document();
    let schemas = &doc["components"]["schemas"];
    let node = &schemas["Node"];
    for field in ["remote_control_terminal", "rex_url"] {
        let required = node["required"].as_array().expect("required");
        assert!(!required.contains(&json!(field)), "Node.{field}");
        assert!(node["properties"][field].is_object(), "Node.{field}");
    }
    assert_eq!(
        node["properties"]["remote_control_terminal"]["$ref"],
        "#/components/schemas/NodeRemoteControlTerminalStatus"
    );
    assert_eq!(
        schemas["NodeRemoteControlTerminalStatus"]["enum"],
        json!(["off", "not_installed", "starting", "ready", "failed"])
    );
    assert_eq!(
        schemas["NodeRoleSettings"]["properties"]["remote_control_terminal"]["type"],
        json!(["boolean", "null"])
    );
}

/// Node's WireGuard and broker health are always-written objects whose own `status` says `unknown`, optional in the
/// document so a client reading an older Hub still decodes its Node; both share one status and reason vocabulary.
#[test]
fn node_network_health_is_optional_and_shares_one_unknown_convention() {
    let doc = document();
    let schemas = &doc["components"]["schemas"];
    let node = &schemas["Node"];
    for (field, schema_name) in [
        ("wireguard", "WireGuardHealth"),
        ("broker", "BrokerHealth"),
        ("dns_resolution", "DnsResolutionHealth"),
        ("private_route", "PrivateRouteHealth"),
    ] {
        assert!(
            !node["required"]
                .as_array()
                .expect("required")
                .contains(&json!(field)),
            "Node.{field} must stay optional"
        );
        assert_eq!(
            node["properties"][field],
            json!({"$ref": format!("#/components/schemas/{schema_name}")}),
            "Node.{field}"
        );
        // DNS resolution holds one health reading per probe.
        if schema_name == "DnsResolutionHealth" {
            for side in ["private", "public"] {
                assert_eq!(
                    schemas[schema_name]["properties"][side]["$ref"],
                    "#/components/schemas/DnsProbeHealth"
                );
            }
            continue;
        }
        let health = &schemas[schema_name];
        assert_eq!(
            health["properties"]["status"]["$ref"],
            "#/components/schemas/HealthStatus"
        );
        assert_eq!(
            health["properties"]["reason"]["oneOf"][0]["$ref"],
            "#/components/schemas/HealthReason"
        );
        for key in ["status", "reason", "observed_at"] {
            assert!(
                health["required"].as_array().unwrap().contains(&json!(key)),
                "{schema_name}.{key}"
            );
        }
    }
    assert_eq!(
        schemas["HealthStatus"]["enum"],
        json!(["ok", "failing", "unknown"])
    );
    let probe = &schemas["DnsProbeHealth"];
    assert_eq!(
        probe["properties"]["status"]["$ref"],
        "#/components/schemas/HealthStatus"
    );
    // The private route says whether it is verified on its own, never implied by DNS health.
    let route = &schemas["PrivateRouteHealth"];
    assert_eq!(route["properties"]["verified"]["type"], "boolean");
    for key in ["name", "resolver", "observed", "intended", "verified"] {
        assert!(
            route["required"].as_array().unwrap().contains(&json!(key)),
            "PrivateRouteHealth.{key}"
        );
    }
    for reason in [
        "no_resolver",
        "resolution_failed",
        "route_unobserved",
        "no_intended_route",
        "route_mismatch",
    ] {
        assert!(
            schemas["HealthReason"]["oneOf"]
                .as_array()
                .map(|v| v.iter().any(|r| r["const"] == reason))
                .or_else(|| schemas["HealthReason"]["enum"]
                    .as_array()
                    .map(|v| v.contains(&json!(reason))))
                .unwrap_or(false),
            "HealthReason {reason}"
        );
    }
    // No credential-bearing field: the broker exposes sanitized targets only.
    let broker = schemas["BrokerHealth"]["properties"].as_object().unwrap();
    assert!(
        broker
            .keys()
            .all(|k| !k.contains("url") && !k.contains("seed") && !k.contains("token"))
    );
}

/// The Hub writes all seven keys even when the agent reported only some facts.
#[test]
fn kernel_observations_are_additive_and_unknown_is_not_false() {
    #[derive(serde::Deserialize)]
    struct Snapshot {
        kernel: Option<KernelObservation>,
    }
    #[derive(serde::Deserialize)]
    struct EarlierReader {
        reboot_required: bool,
    }

    let fixture: Value = serde_json::from_str(include_str!("node-kernel.json")).expect("fixture");
    let read = |key: &str| {
        serde_json::from_value::<Snapshot>(fixture[key].clone())
            .expect("snapshot")
            .kernel
    };
    assert_eq!(read("without_kernel"), None);
    assert_eq!(read("unavailable"), None);
    let mut observation = read("partial").expect("partial observation");
    let schema = &document()["components"]["schemas"]["KernelObservation"];
    let unknown = serde_json::to_value(&observation).expect("wire");
    let fields = schema["properties"].as_object().expect("properties");
    assert_eq!(schema["required"], json!(fields.keys().collect::<Vec<_>>()));
    for (field, property) in fields {
        let kind = if field == "security_update_available" {
            "boolean"
        } else {
            "string"
        };
        assert_eq!(property["type"], json!([kind, "null"]), "{field}");
        assert_eq!(
            unknown.get(field),
            Some(&fixture["partial"]["kernel"][field]),
            "{field}"
        );
    }
    for field in ["observed_at", "security_checked_at"] {
        assert_eq!(fields[field]["format"], "date-time");
    }
    observation.security_update_available = Some(false);
    let known = serde_json::to_value(observation).expect("wire");
    assert_eq!(known["security_update_available"], false);

    let mut answer = fixture["update"].clone();
    let earlier: EarlierReader = serde_json::from_value(answer.clone()).expect("earlier reader");
    assert!(!earlier.reboot_required);
    answer["kernel"]["future_field"] = json!(42);
    let snapshot: Snapshot = serde_json::from_value(answer).expect("unknown field");
    assert_eq!(
        serde_json::to_value(snapshot.kernel).expect("wire"),
        fixture["update"]["kernel"]
    );
}

/// Only keywords the TypeScript bridge reads (`contracts/typescript/src/schema.ts`) appear in the
/// derived schemas, so a derived component never becomes a type no value satisfies there.
#[test]
fn derived_schemas_use_only_the_documents_keywords() {
    const KEYWORDS: [&str; 13] = [
        "description",
        "format",
        "example",
        "examples",
        "title",
        "type",
        "enum",
        "properties",
        "required",
        "additionalProperties",
        "items",
        "oneOf",
        "$ref",
    ];
    fn walk(at: &str, schema: &Value) {
        let Some(object) = schema.as_object() else {
            return;
        };
        for (k, v) in object {
            assert!(KEYWORDS.contains(&k.as_str()), "{at}: {k}");
            match k.as_str() {
                "properties" => {
                    for (field, p) in v.as_object().into_iter().flatten() {
                        walk(&format!("{at}/{field}"), p);
                    }
                }
                "items" | "additionalProperties" => walk(&format!("{at}/{k}"), v),
                "oneOf" => v
                    .as_array()
                    .into_iter()
                    .flatten()
                    .for_each(|s| walk(&format!("{at}/oneOf"), s)),
                _ => {}
            }
        }
    }
    for (name, schema) in &components() {
        walk(name, schema);
    }
}

/// Each documented example of a JSON answer decodes with the operation's own reader.
#[test]
fn every_example_decodes_with_its_operation() {
    let doc = document();
    for op in operations() {
        for r in op.responses {
            let Body::Json { examples, .. } = r.body else {
                continue;
            };
            for e in examples {
                let at = format!(
                    "/paths/{}/{}/responses/{}/content/application~1json/examples/{}/value",
                    op.path.replace('/', "~1"),
                    op.method.openapi_key(),
                    r.status,
                    e.name
                );
                let value = doc.pointer(&at).expect("example");
                let bytes = serde_json::to_vec(value).expect("JSON");
                let ok = match op.operation_id {
                    "conn-environment-session" => {
                        session::Answer::decode(r.status, &bytes).map(|_| ())
                    }
                    "operation-show" => show::decode(r.status, &bytes).map(|_| ()),
                    "instance-wake" => wake::decode(r.status, &bytes).map(|_| ()),
                    "conn-me" => conn_me::decode(r.status, &bytes).map(|_| ()),
                    "instance-resolve" => resolve::decode(r.status, &bytes).map(|_| ()),
                    "project-destination-resolve" => {
                        destination::decode(r.status, &bytes).map(|_| ())
                    }
                    "devices-node-token" => node_devices::decode(r.status, &bytes).map(|_| ()),
                    "remote-control-node-token" => node_token::decode(r.status, &bytes).map(|_| ()),
                    "remote-control-token" => remote_control::decode(r.status, &bytes).map(|_| ()),
                    other => panic!("{other}: no reader"),
                };
                ok.unwrap_or_else(|err| panic!("{at}: {err}"));
            }
        }
    }
}

#[test]
fn no_example_or_schema_carries_a_real_secret() {
    let doc = document();
    let session = doc.pointer(SESSION_PATH).expect("session").to_string();
    let show = doc.pointer(SHOW_PATH).expect("show").to_string();
    assert!(session.contains("\"access_token\":\"fixture-token\""));
    assert!(
        !show.contains("access_token"),
        "operation:show carries no token"
    );
}

/// The wake route keeps its shared parameters, the optional `Idempotency-Key` header among them,
/// and every refusal the hand-written route documented.
#[test]
fn wake_keeps_its_parameters_and_refusals() {
    let doc = document();
    let wake = doc.pointer(WAKE_PATH).expect("wake");
    assert_eq!(
        wake["parameters"],
        json!([
            { "$ref": "#/components/parameters/InstanceId" },
            { "$ref": "#/components/parameters/IdempotencyKey" }
        ])
    );
    assert_eq!(
        doc["components"]["parameters"]["IdempotencyKey"]["required"],
        json!(false)
    );
    assert!(wake.get("requestBody").is_none(), "no body");
    let statuses: Vec<&String> = wake["responses"]
        .as_object()
        .expect("responses")
        .keys()
        .collect();
    assert_eq!(statuses, ["202", "403", "404", "409", "422"]);
    assert_eq!(
        wake["responses"]["202"]["content"]["application/json"]["schema"],
        json!({ "$ref": "#/components/schemas/OperationEnvelope" })
    );
    assert_eq!(
        wake["responses"]["422"],
        json!({ "$ref": "#/components/responses/ValidationFailed" })
    );
}

/// `conn:me` publishes the wire type the Hub writes, and the bound answer of the hand-written
/// `PUT /conn/me/profile` (the same body) keeps the same fields and types.
#[test]
fn conn_me_names_its_wire_type() {
    let doc = document();
    let me = doc.pointer(ME_PATH).expect("conn-me");
    assert_eq!(
        me["responses"]["200"]["content"]["application/json"]["schema"]["properties"]["data"],
        json!({ "$ref": "#/components/schemas/ConnMe" })
    );
    assert_eq!(
        me["responses"]["409"]["description"],
        json!("The conn extension is off (`extension.disabled`).")
    );
    assert!(me.get("parameters").is_none());
    let derived = &doc["components"]["schemas"]["ConnMe"];
    let put = doc
        .pointer(&format!(
            "{ME_PROFILE_PATH}/responses/200/content/application~1json/schema/properties/data"
        ))
        .expect("PUT stays hand-written");
    assert!(put.get("$ref").is_none(), "PUT is not an exporter slot");
    assert_eq!(derived["required"], put["required"]);
    let put_profile = &put["properties"]["profile"]["oneOf"][0];
    let profile = &derived["properties"]["profile"];
    assert_eq!(profile["type"], json!(["object", "null"]));
    assert_eq!(profile["required"], put_profile["required"]);
    for (field, p) in put_profile["properties"].as_object().expect("fields") {
        assert_eq!(profile["properties"][field]["type"], p["type"], "{field}");
        assert_eq!(
            profile["properties"][field]["format"], p["format"],
            "{field}"
        );
    }
}

/// `delivery_revisions` is an owned slot of the task schema, derived from `TaskDeliveryRevision`, and optional: only
/// the top-level task GET carries it.
#[test]
fn delivery_revisions_is_derived_and_optional() {
    let doc = document();
    let task = &doc["components"]["schemas"]["Task"];
    let required = task["required"].as_array().expect("required");
    assert!(!required.contains(&json!("delivery_revisions")));
    let revisions = &task["properties"]["delivery_revisions"];
    assert_eq!(revisions["type"], "array");
    let stages = &revisions["items"]["properties"]["stages"];
    assert_eq!(
        stages["required"],
        json!([
            "review",
            "checks",
            "preview",
            "pr",
            "queue",
            "merge",
            "deployment",
            "verification"
        ])
    );
    assert_eq!(
        stages["properties"]["deployment"]["properties"]["state"]["enum"],
        json!([
            "passed",
            "active",
            "pending",
            "failed",
            "blocked",
            "superseded",
            "not_applicable"
        ])
    );

    let mut edited = document();
    edited["components"]["schemas"]["Task"]["properties"]
        .as_object_mut()
        .expect("task properties")
        .shift_remove("delivery_revisions");
    let assembly = assemble_value(&edited).expect("assembles");
    assert_eq!(
        assembly.drift,
        ["+/components/schemas/Task/properties/delivery_revisions".to_owned()]
    );
    assert!(assembly.to_bytes() == DOCUMENT, "the write restores it");
}

#[test]
fn queued_task_mutations_return_the_parent() {
    let doc = document();
    let task = &doc["paths"]["/api/v1/tasks/{task}"];
    for method in ["patch", "delete"] {
        let responses = &task[method]["responses"];
        assert_eq!(
            responses["200"]["content"]["application/json"]["schema"]["properties"]["data"]["$ref"],
            "#/components/schemas/Task"
        );
        assert!(
            responses["409"]["description"]
                .as_str()
                .expect("conflict")
                .contains("tasks.provisioning")
        );
    }
    assert!(
        doc["components"]["schemas"]["Task"]["properties"]["todo_readiness"]["description"]
            .as_str()
            .expect("readiness")
            .contains("optional brief review")
    );
}

#[test]
fn task_objective_inputs_and_derived_read_contract() {
    let mut doc = document();
    for (path, method) in [
        ("/api/v1/tasks", "post"),
        ("/api/v1/tasks/{task}", "patch"),
        ("/api/v1/tasks/annotator-batches", "post"),
    ] {
        let body =
            &doc["paths"][path][method]["requestBody"]["content"]["application/json"]["schema"];
        assert_eq!(body["additionalProperties"], false);
        for key in ["parent_id", "subtasks", "deliverables", "position"] {
            assert!(body["properties"].get(key).is_none());
        }
        assert_eq!(
            body["required"]
                .as_array()
                .is_some_and(|fields| fields.contains(&json!("objectives"))),
            path == "/api/v1/tasks"
        );
        let input = &doc["paths"][path][method]["requestBody"]["content"]["application/json"]["schema"]
            ["properties"]["objectives"];
        assert_eq!(input["minItems"], 1);
        assert_eq!(
            input["items"]["$ref"],
            "#/components/schemas/TaskObjectiveInput"
        );
    }
    let schemas = &doc["components"]["schemas"];
    assert_eq!(
        schemas["TaskObjectiveInput"]["properties"]["checked"]["const"],
        false
    );
    assert!(schemas.get("TaskOrchestration").is_none());
    assert!(
        schemas["Project"]["properties"]
            .get("task_orchestration")
            .is_none()
    );
    for name in ["parent_id", "deliverables", "subtasks"] {
        assert!(schemas["Task"]["properties"].get(name).is_some(), "{name}");
    }
    let task = &mut doc["components"]["schemas"]["Task"];
    assert!(
        !task["required"]
            .as_array()
            .unwrap()
            .contains(&json!("objectives"))
    );
    let items = &task["properties"]["objectives"]["items"];
    assert_eq!(
        items["required"],
        json!(["id", "position", "title", "checked"])
    );
    assert_eq!(items["properties"]["checked"]["type"], "boolean");
    task["properties"]
        .as_object_mut()
        .unwrap()
        .shift_remove("objectives");
    let check = &mut doc["components"]["schemas"]["TaskCheck"];
    assert!(
        check["required"]
            .as_array()
            .unwrap()
            .contains(&json!("objective_results"))
    );
    let results = check["properties"]
        .as_object_mut()
        .unwrap()
        .shift_remove("objective_results")
        .unwrap();
    assert_eq!(
        results["items"]["required"],
        json!(["id", "status", "exit_code", "output", "seconds"])
    );
    assert_eq!(
        results["items"]["properties"]["status"]["enum"],
        json!(["passed", "failed"])
    );
    assert!(assemble_value(&doc).unwrap().to_bytes() == DOCUMENT);
}

#[test]
fn task_list_documents_summary_lanes_and_page_totals() {
    let doc = document();
    let list = &doc["paths"]["/api/v1/tasks"]["get"];
    let parameter = |name| {
        list["parameters"]
            .as_array()
            .expect("query")
            .iter()
            .find(|param| param["name"] == name)
            .expect("parameter")["schema"]["enum"]
            .clone()
    };
    assert_eq!(parameter("view"), json!(["summary"]));
    assert_eq!(
        parameter("lane"),
        json!(["backlog", "todo", "in_progress", "done", "open"])
    );
    let page = &list["responses"]["200"]["content"]["application/json"]["schema"]["properties"];
    assert_eq!(
        page["data"]["items"]["oneOf"][0]["$ref"],
        "#/components/schemas/TaskListItem"
    );
    assert_eq!(
        page["data"]["items"]["oneOf"][1]["$ref"],
        "#/components/schemas/TaskSummary"
    );
    assert_eq!(
        page["meta"]["properties"]["lane_counts"]["$ref"],
        "#/components/schemas/TaskLaneCounts"
    );
    let schemas = &doc["components"]["schemas"];
    assert_eq!(
        schemas["TaskLaneCounts"]["required"],
        json!(["backlog", "todo", "in_progress", "done"])
    );
    let fields = &schemas["TaskSummary"]["properties"];
    let full = &schemas["TaskListItem"];
    assert_eq!(full["required"], schemas["Task"]["required"]);
    assert_eq!(full["properties"]["status"], fields["status"]);
    // The credential guards tell a token count from a secret by the type in place.
    assert_eq!(
        full["properties"]["tokens"]["type"],
        json!(["integer", "null"])
    );
    let mut statuses = parameter("status");
    assert_eq!(statuses, schemas["Task"]["properties"]["status"]["enum"]);
    statuses
        .as_array_mut()
        .expect("status enum")
        .extend([json!("reserved"), json!("settling")]);
    assert_eq!(fields["status"]["enum"], statuses);
    assert_eq!(
        fields["started_at"],
        schemas["Task"]["properties"]["started_at"]
    );
    assert_eq!(
        fields["subtask_counts"]["properties"]["total"]["type"],
        "integer"
    );
    assert!(fields.get("brief").is_none());
    for (name, kind) in [
        ("number", json!("integer")),
        ("todo_since", json!(["string", "null"])),
        ("merged_at", json!(["string", "null"])),
        ("tokens", json!(["integer", "null"])),
        ("line_diff", json!(["object", "null"])),
        ("objective_counts", json!(["object", "null"])),
        ("pull_request", json!(["object", "null"])),
    ] {
        assert_eq!(fields[name]["type"], kind, "{name}");
        assert_eq!(fields[name], schemas["Task"]["properties"][name], "{name}");
    }
    // Both are live, and the reads that show them say so with their charts.
    for name in ["tokens", "line_diff"] {
        let text = fields[name]["description"].as_str().expect("description");
        assert!(text.contains("about every 20 seconds"), "{name}");
        for flow in [
            include_str!("../../../docs/flows/task/list.mmd"),
            include_str!("../../../docs/flows/task/show.mmd"),
        ] {
            assert!(flow.contains(&format!("`{name}`")), "{name}");
        }
    }
    for name in ["state", "checks"] {
        let field = &fields["pull_request"]["properties"][name];
        assert_eq!(field["type"], json!(["string", "null"]), "{name}");
    }
    let pull = &fields["pull_request"];
    assert_eq!(
        pull["properties"]["state"]["enum"],
        json!(["open", "merged", "closed", null])
    );
    for name in ["is_draft", "in_merge_queue"] {
        let field = &pull["properties"][name];
        assert_eq!(field["type"], json!(["boolean", "null"]), "{name}");
        let required = pull["required"].as_array().expect("required");
        assert!(required.contains(&json!(name)), "{name}");
        for flow in [
            include_str!("../../../docs/flows/task/list.mmd"),
            include_str!("../../../docs/flows/task/show.mmd"),
        ] {
            assert!(flow.contains(&format!("`{name}`")), "{name}");
        }
    }
    // The full list takes the field from the task read.
    assert_eq!(
        full["properties"]["pull_request"]["$ref"],
        "#/components/schemas/Task/properties/pull_request"
    );
}
