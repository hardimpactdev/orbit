//! The macOS agent's orders from NATS JetStream.

use std::sync::Arc;

use async_nats::jetstream;
use orbit_proto::seal::SealKey;

use super::orders::MacOrderHandler;
use crate::journal::Journal;
use crate::orders::{ACK_WAIT, JetStreamReceipts, OrderConsumer};

/// Pulls this Mac's orders from JetStream on demand and replies with durable receipts. Admission, journaling, receipts and
/// settlement are the ones of the Linux agent ([`OrderConsumer`]).
pub(super) async fn run_orders(
    client: &async_nats::Client,
    prefix: &str,
    seal: Arc<SealKey>,
    journal: Journal,
    handler: MacOrderHandler,
) -> anyhow::Result<()> {
    let js = jetstream::new(client.clone());
    match journal.prune() {
        Ok(0) => {}
        Ok(n) => tracing::info!(results = n, "pruned old journal results"),
        Err(err) => tracing::warn!(%err, "journal prune failed"),
    }
    let node = handler.ctx.wire.clone();
    let consumer = Arc::new(OrderConsumer {
        journal,
        seal,
        receipts: JetStreamReceipts::new(js.clone(), prefix.to_owned(), node.clone()),
        node,
        handler,
    });
    consumer.run(&js, prefix, ACK_WAIT).await
}
