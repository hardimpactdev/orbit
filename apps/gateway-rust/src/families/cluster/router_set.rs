use crate::families::{EngineHandler, receipt_plan};

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == "cluster.router_set",
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};
