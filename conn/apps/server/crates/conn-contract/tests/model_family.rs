//! Conn consumes the Hub's public projection without linking the Hub or replaying its policy.

use conn_contract::{
    OrbitModelCatalogAck, OrbitModelCatalogDelivery, ServerConfigStreamProviderStatusesEvent,
    ServerProvidersItemItemModelsItem, from_json, to_json,
};
use serde_json::{Value, json};

fn delivery(case: &str) -> Value {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../../contracts/ai-router-models.json"
    ))
    .expect("sanitized AI Router fixture");
    let catalog = &fixture[case]["answer"]["catalog"];
    json!({"environmentId": "env-test", "revision": catalog["revision"], "catalog": catalog})
}

#[test]
fn model_family_hub_catalog_and_ack_round_trip() {
    for case in ["list", "pin", "unavailable", "clear"] {
        let wire = delivery(case);
        let request: OrbitModelCatalogDelivery = from_json(wire.clone()).expect("Hub delivery");
        assert_eq!(to_json(&request), wire, "catalog changed for {case}");
        for applied in [true, false] {
            let response = json!({"applied": applied, "revision": request.catalog.revision});
            let ack: OrbitModelCatalogAck = from_json(response.clone()).expect("Agent ack");
            assert_eq!(ack.revision, request.revision);
            assert_eq!(to_json(&ack), response);
        }
    }
}

#[test]
fn model_family_hub_catalog_reads_optional_effort_levels_and_context_window() {
    let wire = delivery("list");
    let request: OrbitModelCatalogDelivery = from_json(wire.clone()).expect("Hub delivery");
    let row = |id: &str| {
        request
            .catalog
            .models
            .iter()
            .find(|m| m.id == id)
            .expect("fixture model")
    };
    let both = row("gpt-6.10-astra");
    assert_eq!(
        both.effort_levels.as_deref(),
        Some(&["low", "medium", "high", "xhigh", "max"].map(String::from)[..])
    );
    assert_eq!(both.context_window, Some(272_000));
    let levels_only = row("gpt-6.3-astra");
    assert!(levels_only.effort_levels.is_some() && levels_only.context_window.is_none());
    let none = row("gpt-image-1");
    assert!(none.effort_levels.is_none() && none.context_window.is_none());
    assert_eq!(to_json(&request), wire);
    let marker = "synthetic-private-value";
    for (field, value) in [
        ("effort_levels", json!(marker)),
        ("context_window", json!(marker)),
        ("context_size", json!(marker)),
    ] {
        let mut invalid = wire.clone();
        invalid["catalog"]["models"][0][field] = value;
        let error = from_json::<OrbitModelCatalogDelivery>(invalid).expect_err(field);
        assert!(!error.to_string().contains(marker), "rejected input leaked");
    }
}

#[test]
fn model_family_provider_status_keeps_local_version_hint_and_options() {
    let wire = json!({
        "version": 1, "type": "providerStatuses",
        "payload": {"providers": [{
            "instanceId": "claude-work", "driver": "claudeAgent", "enabled": true,
            "installed": true, "version": null, "status": "ready",
            "auth": {"status": "authenticated"}, "checkedAt": "2026-12-22T00:00:00Z",
            "models": [{
                "slug": "claude-opus-5-5", "name": "Claude Opus 5.5",
                "isCustom": false, "isLegacy": false,
                "capabilities": {
                    "family": {"key": "opus", "label": "Opus", "version": "5.5", "newerVersion": "5.6"},
                    "optionDescriptors": [{"type": "boolean", "id": "fastMode", "label": "Fast"}]
                }
            }, {
                "slug": "claude-opus-5-4", "name": "Claude Opus 5.4",
                "isCustom": false, "isLegacy": true,
                "capabilities": {"family": {"key": "opus", "label": "Opus", "version": "5.4"}}
            }]
        }]}
    });
    let event: ServerConfigStreamProviderStatusesEvent =
        from_json(wire.clone()).expect("provider status");
    assert_eq!(to_json(&event), wire);
}

#[test]
fn model_family_old_provider_rows_keep_their_wire_shape() {
    for capabilities in [Value::Null, json!({"optionDescriptors": []})] {
        let wire = json!({
            "slug": "gpt-6.3-astra", "name": "Astra", "isCustom": false,
            "capabilities": capabilities
        });
        let model: ServerProvidersItemItemModelsItem = from_json(wire.clone()).expect("old row");
        assert_eq!(to_json(&model), wire);
        assert!(model.capabilities.and_then(|caps| caps.family).is_none());
    }
}

#[test]
fn model_family_rejects_invalid_envelopes_without_echoing_input() {
    let mut missing_pin = delivery("pin");
    missing_pin["catalog"]["families"][0]
        .as_object_mut()
        .expect("fixture family")
        .remove("pin");
    let mut extra = delivery("list");
    let marker = "synthetic-private-value";
    extra["catalog"]["models"][0]["credentials"] = json!(marker);
    let valid = delivery("list");
    let mut future = valid.clone();
    future["catalog"]["schema_version"] = json!(2);
    let mut positional_family = delivery("pin");
    positional_family["catalog"]["families"][0] = json!([
        "codex",
        "astra",
        "Astra",
        "gpt-6.10-astra",
        "gpt-6.3-astra",
        "gpt-6.3-astra"
    ]);
    let mut positional_model = delivery("pin");
    positional_model["catalog"]["models"][0] = json!([
        "codex",
        "gpt-6.10-astra",
        "GPT-6.10 Astra",
        "astra",
        "6.10",
        true
    ]);
    for invalid in [
        missing_pin,
        extra,
        future,
        positional_family,
        positional_model,
        json!({"environmentId": "env-test", "revision": 7, "catalog": [1, 7, [], []]}),
        json!(["env-test", valid["revision"], valid["catalog"]]),
        json!({"environmentId": "env-test", "catalog": valid["catalog"]}),
        json!({"environmentId": "env-test", "revision": 1, "catalog": valid["catalog"]}),
        json!({"environmentId": " ", "revision": valid["revision"], "catalog": valid["catalog"]}),
        json!({"environmentId": "env-test", "revision": -1, "catalog": valid["catalog"]}),
        json!({"environmentId": "env-test", "revision": 1, "catalog": marker}),
    ] {
        let error = from_json::<OrbitModelCatalogDelivery>(invalid).expect_err("invalid delivery");
        assert!(!error.to_string().contains(marker), "rejected input leaked");
    }
}

#[test]
fn model_family_duplicate_revision_is_ambiguous() {
    let body = r#"{"environmentId":"env-test","revision":6,"revision":7,
        "catalog":{"schema_version":1,"revision":7,"families":[],"models":[]}}"#;
    assert!(serde_json::from_str::<OrbitModelCatalogDelivery>(body).is_err());
}
