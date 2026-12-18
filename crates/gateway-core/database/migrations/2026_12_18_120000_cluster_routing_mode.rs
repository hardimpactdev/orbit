use laravel::db::Transaction;

/// Each Cluster's explicit routing mode and the proved direct-HTTPS DNS answers of a Cluster in `direct` mode.
///
/// Every existing Cluster reads as `router`, which keeps its current behavior: an active Router answers its private
/// names, and a Cluster without one serves no private Route while it is active. Only `cluster:mode:set` records
/// `direct`, after it proves every member's names. The schema's Cluster setup applies the same idempotent change, so
/// a database whose Cluster records it creates later gets it too.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    crate::app::schema_migration::ensure_cluster_routing_mode(tx).await
}
