use crate::families::{EngineHandler, receipt_plan};

pub(super) const ENGINE_HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == "conn.environment_renew",
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};
