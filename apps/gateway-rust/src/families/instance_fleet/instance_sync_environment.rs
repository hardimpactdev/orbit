use crate::families::{EngineHandler, receipt_plan};

pub(crate) const PLAN: &str = "instance.sync_environment.r1";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == "instance.sync_environment",
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

crate::families::engine_handler!(HANDLER);

crate::families::local_plan!(PLAN);
