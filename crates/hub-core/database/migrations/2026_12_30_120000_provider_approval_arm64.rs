use laravel::db::Transaction;
use orbit_proto::provider_cli::ApprovedSet;
use serde_json::Value;

/// A fleet still proving a newer release can hold the two-platform set from 6ffc48c290.
/// Match the entire set, including every URL and digest. Keep these pins independent of
/// future Core YAML edits so a restore never picks up a different version.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let Some(record) = tx
        .query("SELECT record FROM provider_approval WHERE id = 1")
        .scalar::<String>()
        .await?
    else {
        return Ok(());
    };
    let invalid = |e: serde_json::Error| laravel::Error::msg(e.to_string());
    let mut approval: Value = serde_json::from_str(&record).map_err(invalid)?;
    let full: ApprovedSet =
        serde_json::from_str(include_str!("../provider-approval-arm64.json")).map_err(invalid)?;
    full.validate().map_err(laravel::Error::msg)?;
    let pair = serde_json::to_value(full.clone().without_linux_arm64()).map_err(invalid)?;
    let mut changed = false;
    for path in ["/clis", "/first/clis", "/previous/clis"] {
        if let Some(set) = approval.pointer_mut(path)
            && *set == pair
        {
            *set = serde_json::to_value(&full).map_err(invalid)?;
            changed = true;
        }
    }
    if changed {
        tx.query("UPDATE provider_approval SET record = ?1 WHERE id = 1")
            .bind(approval.to_string())
            .statement()
            .await?;
    }
    Ok(())
}
