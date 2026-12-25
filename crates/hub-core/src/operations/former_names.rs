//! Orders for an Agent from before the rename.
//!
//! An Agent that does not announce [`orbit_proto::PRESENT_NAMES_CAPABILITY`] ignores a member it does not know and refuses
//! a target it does not know. Its node would look drifted however often it converges, and could sign and install nothing,
//! until its Agent updates. The Hub therefore names everything as such an Agent reads it, at the one place that seals
//! orders.

use orbit_proto::action;
use orbit_proto::macos_app_install::ApprovedMacApp;
use orbit_proto::macos_signing::{ApprovedBinary, ApprovedBundle};
use serde_json::Value;

/// Gives the members and targets of an order of `kind` the names they had before.
pub(super) fn apply(kind: &str, params: &mut Value) {
    match kind {
        action::NODE_CONVERGE => rename(params, "conn_server", "station"),
        action::MACOS_APP_SIGN => {
            target(params, "bundle", |name| {
                ApprovedBundle::from_wire_name(name).map(ApprovedBundle::former_wire_name)
            });
            target(params, "binary", |name| {
                ApprovedBinary::from_wire_name(name).map(ApprovedBinary::former_wire_name)
            });
        }
        action::MACOS_APP_INSTALL => target(params, "app", |name| {
            ApprovedMacApp::from_slug(name).map(ApprovedMacApp::slug)
        }),
        action::INSTANCE_CREATE | action::INSTANCE_DEPLOY => fleet_at(params, "/nested"),
        action::INSTANCE_DESTROY => fleet_at(params, "/fleet"),
        action::INSTANCE_REPLICA => fleet_at(params, "/plan/nested"),
        _ => {}
    }
}

/// The nested fleet at `pointer`.
fn fleet_at(params: &mut Value, pointer: &str) {
    if let Some(value) = params.pointer_mut(pointer) {
        fleet(value);
    }
}

/// A nested fleet's inner Hub guest.
pub(crate) fn fleet(fleet: &mut Value) {
    rename(fleet, "hub", "gateway");
}

fn rename(value: &mut Value, present: &str, former: &str) {
    if let Some(members) = value.as_object_mut()
        && let Some(member) = members.remove(present)
    {
        members.insert(former.to_owned(), member);
    }
}

/// A built-in target. One that a node's own policy file defines keeps its ID.
fn target(params: &mut Value, member: &str, former: impl Fn(&str) -> Option<&'static str>) {
    if let Some(name) = params.get_mut(member)
        && let Some(former) = name.as_str().and_then(former)
    {
        *name = former.into();
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_order_has_the_names_an_earlier_agent_reads() {
        let fleet = json!({"api": "http://10.0.0.1:8080", "hub": "inner", "nodes": ["n"]});
        let earlier = json!({"api": "http://10.0.0.1:8080", "gateway": "inner", "nodes": ["n"]});
        for (kind, present, former) in [
            (
                action::NODE_CONVERGE,
                json!({"roles": ["app-dev"], "conn_server": {"commit": "c"}}),
                json!({"roles": ["app-dev"], "station": {"commit": "c"}}),
            ),
            (
                action::MACOS_APP_SIGN,
                json!({"bundle": "conn_server"}),
                json!({"bundle": "station"}),
            ),
            (
                action::MACOS_APP_SIGN,
                json!({"binary": "darwin_agent"}),
                json!({"binary": "darwin_technician"}),
            ),
            (
                action::MACOS_APP_INSTALL,
                json!({"app": "conn"}),
                json!({"app": "commander"}),
            ),
            (
                action::INSTANCE_DEPLOY,
                json!({"nested": fleet}),
                json!({"nested": earlier}),
            ),
            (
                action::INSTANCE_DESTROY,
                json!({"nested": true, "fleet": fleet}),
                json!({"nested": true, "fleet": earlier}),
            ),
            (
                action::INSTANCE_REPLICA,
                json!({"plan": {"nested": fleet}}),
                json!({"plan": {"nested": earlier}}),
            ),
        ] {
            let mut params = present;
            apply(kind, &mut params);
            assert_eq!(params, former, "{kind}");
        }
        // Nothing to rename, and nothing added.
        for (kind, same) in [
            (action::NODE_CONVERGE, json!({"roles": ["hub"]})),
            (action::MACOS_APP_SIGN, json!({"bundle": "orbit_agent"})),
            (action::MACOS_APP_SIGN, json!({"bundle": "acme-app"})),
            (action::MACOS_APP_INSTALL, json!({"app": "acme-app"})),
            (action::INSTANCE_CREATE, json!({"instance_id": 7})),
            (
                action::INSTANCE_DESTROY,
                json!({"nested": false, "fleet": null}),
            ),
        ] {
            let mut params = same.clone();
            apply(kind, &mut params);
            assert_eq!(params, same, "{kind}");
        }
    }
}
