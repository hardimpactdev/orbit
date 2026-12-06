-- The groups the Rust writer cancels (RustTaskCancel, apps/gateway-rust/src/task_cancel.rs): a top-level group that holds no
-- workspace and whose cancel only ends records, as TaskGroupEnding::settle does. Every other group falls back to PHP admission.
-- The exclusions are the cases PHP handles beyond that settle: a task copy (its destroy), an open or held Operation (cancelOpen and
-- the lock), reviewed or approved work (assertOnOrigin), an open question or assistance request, a maintenance group, a PR, and an
-- ended group.
SELECT EXISTS (
    SELECT 1 FROM tasks AS t
    WHERE t.id = ? AND t.project_id = ? AND t.parent_id IS NULL
      AND t.status NOT IN ('completed', 'cancelled', 'failed')
      AND t.taskable_type IS NULL AND t.taskable_id IS NULL
      AND t.pr_url IS NULL AND t.watched_pr_url IS NULL AND t.maintenance IS NULL
      -- A group asking for assistance stays with PHP, which clears the request when the group ends (TaskAssistance).
      AND t.assistance_requested = 0 AND t.assistance_kind IS NULL AND t.assistance_question IS NULL
      AND NOT EXISTS (SELECT 1 FROM instances WHERE task_workspace_owner_id = t.id)
      AND NOT EXISTS (SELECT 1 FROM task_questions WHERE task_id = t.id AND status IN ('open', 'escalated'))
      AND NOT EXISTS (SELECT 1 FROM task_reviewed_commits WHERE task_id = t.id)
      AND NOT EXISTS (SELECT 1 FROM task_comments WHERE task_group_id = t.id AND type = 'approved' AND commit_sha IS NOT NULL)
      AND NOT EXISTS (
          SELECT 1 FROM operations o WHERE o.lock_key = 'task_group:' || t.id
          OR (o.target_type = 'task_group' AND o.target_id = t.id AND (
              o.status NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted')
              OR o.error_code IN ('operation.timed_out', 'swamp.start_uncertain')
          ))
      )
) AS qualified
