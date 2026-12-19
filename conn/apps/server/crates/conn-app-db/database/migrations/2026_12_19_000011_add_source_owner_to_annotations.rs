use laravel::db::Transaction;

/// The thread or draft that owns an annotation (`AnnotationRecord.sourceThreadId` and
/// `sourceDraftId`). An owned annotation is listed to and claimed by its owner thread only. A
/// draft's annotations get their thread when the draft launches it. Rows from before this
/// migration have neither and stay visible to every thread of their project. Additive: an
/// older server still reads the table.
#[expect(
    unreachable_pub,
    reason = "laravel::db::migrations! requires pub fn migrate inside its generated private module"
)]
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    laravel::db::query!(
        tx,
        "ALTER TABLE annotations ADD COLUMN source_thread_id TEXT"
    )
    .statement()
    .await?;
    laravel::db::query!(
        tx,
        "ALTER TABLE annotations ADD COLUMN source_draft_id TEXT"
    )
    .statement()
    .await?;
    laravel::db::query!(
        tx,
        "CREATE INDEX IF NOT EXISTS annotations_project_source_thread \
         ON annotations (project_id, source_thread_id, status, number)"
    )
    .statement()
    .await?;
    laravel::db::query!(
        tx,
        "CREATE INDEX IF NOT EXISTS annotations_project_source_draft \
         ON annotations (project_id, source_draft_id) \
         WHERE source_draft_id IS NOT NULL"
    )
    .statement()
    .await?;
    Ok(())
}
