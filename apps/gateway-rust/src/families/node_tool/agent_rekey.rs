use crate::{
    activity_http::gateway_db,
    engine,
    families::{EngineHandler, receipt_plan},
};

const KIND: &str = "node.agent_rekey";
pub(crate) const PLAN: &str = "node.agent_rekey.r1";
pub(crate) const WRITE_STEP: &str = "write-agent-key";

pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

#[derive(laravel::db::FromRow)]
struct Transfer {
    sealed: String,
}

pub(crate) async fn sealed_transfer(id: i64) -> laravel::Result<String> {
    let row = gateway_db()?
        .query(
            "SELECT t.sealed FROM node_agent_rekey_transfers t
                JOIN operations o ON o.id=t.operation_id
                WHERE t.operation_id=? AND o.kind=? AND o.status='running'",
        )
        .bind(id)
        .bind(KIND)
        .select_one_as::<Transfer>()
        .await
        .map_err(|_| engine::fail("node.agent_rekey_transfer_unavailable"))?;
    row.map(|row| row.sealed)
        .ok_or_else(|| engine::fail("node.agent_rekey_transfer_unavailable"))
}
