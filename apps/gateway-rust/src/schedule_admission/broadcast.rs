//! Schedule record snapshots for the shared Reverb broadcaster.

use laravel::db::AnyTransaction;

/// Capture the Schedule DTO while the admission transaction still holds the record.
pub async fn stage_record(
    tx: &mut AnyTransaction<'_>,
    id: &str,
    created: bool,
) -> laravel::Result<()> {
    tx.query(
        "insert into rust_broadcast_outbox(event, channel, snapshot)
         select ?, 'orbit', json_object(
            'id', s.id, 'target_type', case when s.target_type in ('instance', 'App\\Models\\Instance') then 'instance' else 'node' end, 'target_id', s.target_id, 'name', s.name,
            'calendar', s.calendar, 'command', case when s.runtime_owner='rust_schedule_v1' then json_object(
                'uuid', s.id, 'node', s.host_node_id, 'owner', s.target_type, 'owner_id', s.target_id,
                'revision', m.revision, 'wrapped_key', m.wrapped_key, 'content', m.content,
                'digest', d.command_sha256
            ) else s.command end, 'timeout_seconds', s.timeout_seconds,
            'desired_timer_state', s.desired_timer_state, 'status', s.status, 'failed_step', s.failed_step,
            'error_code', s.error_code, 'last_run_at', strftime('%Y-%m-%dT%H:%M:%S',s.last_run_at)||'+00:00',
            'last_run_status', s.last_run_status
         ) from schedules s left join schedule_native_definitions d on d.schedule_id=s.id
          left join schedule_native_material m on m.schedule_id=d.schedule_id and m.revision=d.material_revision
          where s.id=?",
    )
    .bind(if created { "schedule.created" } else { "schedule.updated" })
    .bind(id)
    .statement()
    .await?;
    Ok(())
}

/// Stage the deletion before removing the locked row.
pub async fn stage_deletion(tx: &mut AnyTransaction<'_>, id: &str) -> laravel::Result<()> {
    tx.query(
        "insert into rust_broadcast_outbox(event, channel, snapshot)
         select 'schedule.deleted', 'orbit', json_object('id', id, 'name', name)
         from schedules where id=?",
    )
    .bind(id)
    .statement()
    .await?;
    Ok(())
}
