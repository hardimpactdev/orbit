use crate::families::{EngineHandler, receipt_plan};

const KIND: &str = "schedule.install_instance_definitions";

pub(crate) const PLAN: &str = "schedule.install_instance_definitions.r1";

pub(super) const ENGINE: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};
