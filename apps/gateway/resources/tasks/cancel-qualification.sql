-- Ordinary keyed public cancel. PHP selects with this predicate under the group flock.
-- Rust repeats it under the SQLite writer, before any changes to the task or its receipt.
SELECT EXISTS (
    SELECT 1
    FROM tasks AS t JOIN projects AS p ON p.id = t.project_id
    WHERE t.id = ?1 AND t.project_id = ?2 AND t.parent_id IS NULL
      AND t.status = 'todo' AND t.review_mode = 'manual' AND t.orchestration = 'external'
      AND t.capacity_wait_reason IS NOT NULL AND t.maintenance IS NULL AND t.pr_url IS NULL
      AND t.taskable_type IS NULL AND t.taskable_id IS NULL
      AND NOT EXISTS (SELECT 1 FROM instances WHERE task_workspace_owner_id = t.id)
      AND t.implementer_agent_driver IS NOT NULL AND t.reviewer_agent_driver IS NOT NULL
      AND t.implementer_model IS NOT NULL AND t.reviewer_model IS NOT NULL
      AND t.preview IS NOT NULL AND t.current_recipe IS NOT NULL
      AND t.assistance_requested = 0 AND t.assistance_kind IS NULL AND t.assistance_question IS NULL
      -- Task::guardHierarchy rejects subtask attributes on the top-level save.
      AND t.ended_pr_notice_thread_id IS NULL
      AND t.ended_pr_notice_key IS NULL
      AND t.ended_pr_notice_state IS NULL
      AND t.position IS NULL
      AND t.implementer_agent_thread_id IS NULL
      AND t.type IS NULL
      AND t.completion_summary IS NULL
      AND t.subtask_start_commit IS NULL
      AND t.completion_attempt IS NULL
      AND t.completion_handoff_comment_id IS NULL
      AND t.completion_reminder_attempt IS NULL
      AND t.completion_reminder_input_id IS NULL
      AND t.completion_handoff_attempt IS NULL
      AND t.completion_handoff_turn_id IS NULL
      AND t.handoff_reopen_reason IS NULL
      AND t.review_attempt IS NULL
      AND t.review_handled_comment_id IS NULL
      AND t.review_reminder_attempt IS NULL
      AND t.review_reminder_input_id IS NULL
      AND t.review_notified_attempt IS NULL
      AND t.review_notified_turn_id IS NULL
      AND t.review_workspace_head IS NULL
      AND t.review_workspace_tree IS NULL
      AND t.review_workspace_lease_id IS NULL
      AND t.deliverables IS NULL
      AND t.deliverable_correction_check_id IS NULL
      AND t.copy_correction_check_id IS NULL
      AND t.deliverable_correction_resume IS NULL
      AND t.fixup_problem IS NULL
      AND t.fixup_head_sha IS NULL
      AND t.communication_failures IS NULL
      AND t.pending_resolution_message IS NULL
      AND t.pending_resolution_reason IS NULL
      AND t.pending_resolution_comment_id IS NULL
      AND t.resolution_delivered_comment_id IS NULL
      AND t.direction_relay_comment_id IS NULL
      AND t.consult_comment_id IS NULL
      AND t.direction_answer_key IS NULL
      AND t.direction_answer_source_turn_id IS NULL
      AND t.provider_retry IS NULL
      AND t.pi_restart_resumes IS NULL
      AND t.pi_restart_key IS NULL
      AND t.pi_restart_thread_id IS NULL
      AND t.pi_restart_source_turn_id IS NULL
      AND t.pi_restart_reservation IS NULL
      AND t.pi_restart_session_revision IS NULL
      AND t.continuation_of_task_id IS NULL
      AND EXISTS (SELECT 1 FROM tasks AS child WHERE child.parent_id = t.id
                  AND child.status NOT IN ('completed', 'failed', 'cancelled'))
      AND NOT EXISTS (SELECT 1 FROM task_questions AS q WHERE q.task_id = t.id
                      AND q.status IN ('open', 'escalated'))
      -- Match TaskFinalReview::approvedCommit and its choice of review evidence.
      AND COALESCE(CASE
          WHEN length(CAST(t.pr_branch AS BLOB)) > 0 OR (
              p.review_and_merge = 1 AND p.source_access = 'github_app'
              AND trim(p.merge_check, char(32, 9, 10, 13, 11)) <> ''
          ) THEN (SELECT sha FROM task_reviewed_commits WHERE task_id = t.id ORDER BY id DESC LIMIT 1)
          ELSE (SELECT commit_sha FROM task_comments WHERE task_group_id = t.id AND type = 'approved'
                AND commit_sha IS NOT NULL ORDER BY id DESC LIMIT 1)
      END, '') = ''
      AND NOT EXISTS (SELECT 1 FROM operations WHERE lock_key = 'task_group:' || t.id)
      AND NOT EXISTS (
          SELECT 1 FROM operations AS o WHERE o.target_type = 'task_group' AND o.target_id = t.id
          AND (o.status NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted')
            OR o.error_code IN ('swamp.start_uncertain', 'executor.result_unknown')
            OR (o.error_code = 'operation.timed_out' AND NOT (
                CASE WHEN json_valid(o.state) THEN
                    COALESCE(json_extract(o.state, '$.native_timeout.native_terminal_status')
                        IN ('succeeded', 'failed', 'cancelled', 'interrupted'), 0)
                    OR (json_type(o.state, '$.native_timeout.no_run_verified_at') IS 'text'
                        AND json_type(o.state, '$.swamp_run_id') IS NULL)
                ELSE 0 END
            )))
      )
) AS qualified
