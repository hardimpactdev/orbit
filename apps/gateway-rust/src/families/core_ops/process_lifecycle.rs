use crate::families::{EngineHandler, receipt_plan};

pub(crate) const PLANS: &[&str] = &[
    "process.create.r1",
    "process.start.r1",
    "process.stop.r1",
    "process.restart.r1",
    "process.destroy.r1",
    "process.update.r1",
    "process.install_instance_definitions.r1",
    "process.upgrade.r1",
];

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| {
        matches!(
            kind,
            "process.create"
                | "process.start"
                | "process.stop"
                | "process.restart"
                | "process.destroy"
                | "process.update"
                | "process.install_instance_definitions"
                | "process.upgrade"
        )
    },
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};
