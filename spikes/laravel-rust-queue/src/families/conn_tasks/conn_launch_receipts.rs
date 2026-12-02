use crate::families::{EngineHandler, receipt_plan};

pub(super) const ENGINE_HANDLER: EngineHandler = EngineHandler {
    supports: |kind| matches!(kind, "conn.launch_inspect" | "conn.launch_dispatch"),
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};
