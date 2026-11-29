<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Models\Activity;
use App\Models\Task;
use App\Models\TaskCheck;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

/**
 * The one rule of a carried approval (docs/reference/tasks.md#a-carried-approval): an approved check's approval carries to a newer
 * passed handoff check of its subtask only when that check's commit wraps a clean Git merge of the approved commit with a commit on
 * the default branch, adds no tree change, and the task's diff against the default branch has the patch-id the approved check recorded.
 * Publish (TaskGroupDone), the merge round and the merge evidence read it alike, so the three never disagree.
 */
final class TaskApprovalCarry
{
    public const string Activity = 'approval carried';

    /** How many carries a chain may hold: each merge round adds one. */
    private const int Depth = 16;

    /** The check whose approval carries to CHECK, and records the carry once; null when CHECK needs a reviewer turn. */
    public static function source(Task $group, TaskCheck $check): ?TaskCheck
    {
        $source = self::decide($group, $check, 0);
        if ($source instanceof TaskCheck && $check->approval_carried_from_check_id !== $source->id) {
            self::record($group, $check, $source);
        }

        return $source;
    }

    /** The newest handoff check of the group on HEAD, when an approval carries to it. */
    public static function onHead(Task $group, string $head): ?TaskCheck
    {
        $subtasks = Task::query()->where('parent_id', $group->id)->pluck('id')->all();
        $check = TaskCheck::query()->whereIn('task_id', $subtasks)->where('kind', TaskCheckKind::Handoff->value)->where('commit_sha', $head)->orderByDesc('id')->first();

        return $check instanceof TaskCheck ? self::source($group, $check) : null;
    }

    private static function decide(Task $group, TaskCheck $check, int $depth): ?TaskCheck
    {
        $facts = $check->merge_facts;
        // A failed check, a rejected one, one with no recorded facts, and every check of a group that requires a final review (ADR 0203) need a reviewer turn.
        if ($depth > self::Depth || $check->kind !== TaskCheckKind::Handoff || $check->status !== TaskCheckStatus::Passed || $check->commit_sha === null
            || self::rejected($check) || ! is_array($facts) || self::finalReview($group)) {
            return null;
        }
        $listed = is_array($facts['parents'] ?? null) ? $facts['parents'] : [];
        $parents = array_values(array_filter($listed, is_string(...)));
        $patch = $facts['patch_id'] ?? null;
        if (count($listed) !== 2 || count($parents) !== 2 || ($facts['git_merge'] ?? null) !== true || ($facts['tree_changed'] ?? null) !== false || ! is_string($patch)) {
            return null;
        }
        $source = TaskCheck::query()->where('task_id', $check->task_id)->where('kind', TaskCheckKind::Handoff->value)->where('id', '<', $check->id)
            ->whereIn('commit_sha', $parents)->orderByDesc('id')->first();
        if (! $source instanceof TaskCheck || ! is_array($source->merge_facts) || ($source->merge_facts['patch_id'] ?? null) !== $patch) {
            return null;
        }
        $other = array_values(array_diff($parents, [$source->commit_sha]));
        $held = $facts['default_parents'] ?? [];
        if (count($other) !== 1 || ! is_array($held) || ! in_array($other[0], $held, true)) {
            return null;
        }

        return self::approved($group, $source, $depth) ? $source : null;
    }

    /** The reviewer thread's newest turn approved exactly SOURCE and sent its text, or an approval carried to SOURCE in turn. */
    private static function approved(Task $group, TaskCheck $source, int $depth): bool
    {
        if (self::rejected($source) || $source->status !== TaskCheckStatus::Passed) {
            return false;
        }
        $subtask = Task::query()->where('parent_id', $group->id)->find($source->task_id);
        if ($subtask instanceof Task && TaskGroupDone::reviewed($group, $subtask, $source) && TaskGroupDone::prText($group, $source) !== null) {
            return true;
        }

        return $source->approval_carried_from_check_id !== null && self::decide($group, $source, $depth + 1)?->id === $source->approval_carried_from_check_id;
    }

    private static function rejected(TaskCheck $check): bool
    {
        return ($check->review_receipt['verdict'] ?? null) === 'changes';
    }

    private static function finalReview(Task $group): bool
    {
        return Task::query()->where('parent_id', $group->id)->where('type', TaskType::FinalReview->value)->exists();
    }

    /** The check's review state names its source; it takes the source's pull request text unless a reviewer sent its own; Activity names both commits. */
    private static function record(Task $group, TaskCheck $check, TaskCheck $source): void
    {
        DB::transaction(static function () use ($group, $check, $source): void {
            $check->update([
                'approval_carried_from_check_id' => $source->id,
                ...($check->pr_text_operation_id === null ? ['pr_title' => $source->pr_title, 'pr_body' => $source->pr_body, 'pr_text_operation_id' => $source->pr_text_operation_id] : []),
            ]);
            $facts = $check->merge_facts ?? [];
            Activity::query()->create([
                'log_name' => 'tasks',
                'description' => self::Activity,
                'subject_type' => Task::class, 'subject_id' => $group->id,
                'properties' => [
                    'task_group_id' => $group->id, 'check_id' => $check->id, 'commit' => $check->commit_sha,
                    'source_check_id' => $source->id, 'source_commit' => $source->commit_sha,
                    'merge' => $facts['wrapped'] ?? null, 'parents' => $facts['parents'] ?? null, 'default_commit' => $facts['default_commit'] ?? null,
                    'patch_id' => $facts['patch_id'] ?? null, 'source_patch_id' => $source->merge_facts['patch_id'] ?? null,
                ],
                'request_id' => (string) Str::uuid(), 'command' => 'task:check', 'status' => 'completed',
            ]);
        });
    }
}
