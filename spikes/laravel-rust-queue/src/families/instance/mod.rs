mod node_service_detach;
mod server_switch;
mod start;

use super::{EngineHandler, receipt_plan};
use receipt_plan::Next;

pub(crate) const LOCAL_PLANS: &[&str] = &["instance.node_service_detach.r1", "instance.server_switch.r1"];

pub(super) const ENGINE_HANDLERS: &[EngineHandler] = &[
    EngineHandler {
        supports: |kind| kind == "instance.node_service_detach",
        advance: |id, deadline| {
            Box::pin(receipt_plan::advance_plan(
                id,
                deadline,
                Some(node_service_detach::next),
            ))
        },
        on_receipt: |node, line| {
            Box::pin(receipt_plan::on_receipt_plan(
                node,
                line,
                Some(node_service_detach::next),
            ))
        },
    },
    EngineHandler {
        supports: |kind| kind == "instance.server_switch",
        advance: |id, deadline| {
            Box::pin(receipt_plan::advance_plan(id, deadline, Some(server_switch::next)))
        },
        on_receipt: |node, line| {
            Box::pin(receipt_plan::on_receipt_plan(node, line, Some(server_switch::next)))
        },
    },
    EngineHandler {
        supports: |kind| kind == "instance.start",
        advance: |id, deadline| {
            Box::pin(receipt_plan::advance_plan(id, deadline, Some(start::next)))
        },
        on_receipt: |node, line| {
            Box::pin(receipt_plan::on_receipt_plan(node, line, Some(start::next)))
        },
    },
];
