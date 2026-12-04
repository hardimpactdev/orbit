use async_nats::jetstream;
use orbit_nats::{events::AuthorityRevokedNotice, subjects};
use std::time::Duration;

/// Publish an already committed managed-authority revision. Ordinary pairing
/// and Gateway session revocations do not publish managed target notices.
pub(in crate::families::conn_tasks) async fn publish_revocation(
    bus: &jetstream::Context,
    notice: &AuthorityRevokedNotice,
) -> Result<(), &'static str> {
    let subject = subjects::target_revoked(&notice.environment_id, notice.generation);
    let payload = serde_json::to_vec(notice).map_err(|_| "conn.notice_invalid")?;
    let ack = tokio::time::timeout(Duration::from_secs(5), async {
        bus.send_publish(
            subject,
            jetstream::message::PublishMessage::build()
                .payload(payload.into())
                .expected_stream(subjects::TARGET_NOTICES),
        )
        .await
        .map_err(|_| "conn.notice_failed")?
        .await
        .map_err(|_| "conn.notice_failed")
    })
    .await
    .map_err(|_| "conn.notice_failed")??;
    if ack.stream != subjects::TARGET_NOTICES {
        return Err("conn.notice_failed");
    }
    Ok(())
}
