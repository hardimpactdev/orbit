//! Record-only Task finish inside the transaction that applies its watch observation.
use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::families::conn_tasks) struct Finish {
    pub group_id: i64,
    pub check_id: i64,
    pub publish_id: i64,
    pub node_id: i64,
}

impl Finish {
    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the admitted identifiers and settlement dependencies explicit"
    )]
    pub(in crate::families::conn_tasks) async fn apply(
        &self,
        tx: &mut AnyTransaction<'_>,
        project_id: i64,
        observation_id: i64,
        url: &str,
        state: &str,
        maintenance: &Value,
        now: &str,
    ) -> laravel::Result<()> {
        if self.group_id <= 0
            || self.check_id <= 0
            || self.publish_id <= 0
            || self.node_id <= 0
            || !matches!(state, "merged" | "closed")
            || maintenance["check_operation_id"] != self.check_id
            || maintenance["publish_operation_id"] != self.publish_id
        {
            return Err(crate::engine::fail(
                "tasks.maintenance_finish_identity_mismatch",
            ));
        }
        let key = format!("maintenance-finish:{}:{}", self.group_id, self.publish_id);
        let fingerprint = hex::encode(Sha256::digest(key.as_bytes()));
        // The enclosing SQLite writer owns both the watch and the finish. Repeat every condition
        // that could have changed since PHP bound the authenticated observation.
        let updated = tx.query("update tasks set status = 'completed', taskable_id = null, taskable_type = null,
            watched_pr_completion = ?, settled_at = ?, reserved_at = null, capacity_wait_reason = null, updated_at = ?
            where id = ? and project_id = ? and parent_id is null and status = 'settling'
                and taskable_id is null and pr_url = ? and watched_pr_url = ? and watched_pr_state = ?
                and (watched_pr_completion is null or watched_pr_completion not in ('merged','closed'))
                and not assistance_requested
                and json_extract(maintenance, '$.check_operation_id') = ?
                and json_extract(maintenance, '$.publish_operation_id') = ?
                and not exists(select 1 from tasks as child where child.parent_id = tasks.id and child.status != 'completed')
                and exists(select 1 from operations where id = ? and kind = 'tasks.check' and target_type = 'task_group'
                    and target_id = tasks.id and status = 'succeeded' and json_extract(result, '$.outcome') = 'passed')
                and exists(select 1 from operations where id = ? and kind = 'tasks.publish' and target_type = 'task_group'
                    and target_id = tasks.id and status = 'succeeded' and json_extract(result, '$.pull_request_url') = ?)
                and not exists(select 1 from operations where target_type = 'task_group' and target_id = tasks.id
                    and status in ('queued','running','waiting'))
                and not exists(select 1 from operations where kind = 'tasks.maintenance_finish' and idempotency_key = ?)
                and exists(select 1 from nodes join node_roles on node_roles.node_id = nodes.id where nodes.id = ?
                    and node_roles.role = 'swamp' and node_roles.status in ('active','provisioning'))")
            .bind(state).bind(now).bind(now).bind(self.group_id).bind(project_id).bind(url).bind(url).bind(state)
            .bind(self.check_id).bind(self.publish_id).bind(self.check_id).bind(self.publish_id).bind(url)
            .bind(&key).bind(self.node_id).statement().await?;
        if updated.rows_affected() != 1 {
            return Ok(());
        }
        let input =
            json!({"group_id": self.group_id, "project_id": project_id, "instance_id": null});
        let result = json!({"group_id": self.group_id, "instance_id": null, "released": true});
        let provenance =
            json!({"engine": {"owner": "rust", "observe_operation_id": observation_id}});
        tx.query("insert into operations (kind, operation_version, child_versions, target_type, target_id, node_id,
            idempotency_key, idempotency_fingerprint, input, result, state, status, sequence, triggered_by,
            started_at, finished_at, created_at, updated_at)
            values ('tasks.maintenance_finish', 1, '[]', 'task_group', ?, ?, ?, ?, ?, ?, ?, 'succeeded', 2, 'project-maintenance', ?, ?, ?, ?)")
            .bind(self.group_id).bind(self.node_id).bind(key).bind(fingerprint)
            .bind(input.to_string()).bind(result.to_string()).bind(provenance.to_string())
            .bind(now).bind(now).bind(now).bind(now).statement().await?;
        Ok(())
    }
}
