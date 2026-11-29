<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Models\Activity;
use App\Models\Operation;
use App\Models\Task;
use App\Models\TaskCheck;
use App\Models\TaskHandoff;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

/**
 * The one rule of a carried approval (docs/reference/tasks.md#a-carried-approval): an approval carries to a newer passed handoff check
 * of its subtask only when that check's commit wraps a clean Git merge of an approved check's commit with a commit on the default branch,
 * adds no tree change, and the task's diff has the patch-id that the approved check itself recorded. The approved check is the one that a
 * reviewer turn with an accepted `approve` receipt reviewed, and any later receipt of the subtask that is not `approve` kills it; a merge
 * commit with no approval takes the carry of its own check's merge in turn. Completion, publish (TaskHandoffs, TaskGroupDone), the
 * merge round, the merge evidence and the work's review read this one chain, so none of them disagree.
 */
final class TaskApprovalCarry
{
    public const string Activity = 'approval carried';

    private const string Approve = 'approve';

    /** The check whose approval carries to CHECK, and records the carry once; null when CHECK needs a reviewer turn. */
    public static function source(Task $group, TaskCheck $check): ?TaskCheck
    {
        return self::carry($group, $check)[1] ?? null;
    }

    /**
     * The validated chain from CHECK back to the approved check: CHECK, the check it carries from, and so on to the check of the commit
     * that a reviewer approved. Empty when no approval carries to CHECK.
     *
     * @return list<TaskCheck>
     */
    public static function chain(Task $group, TaskCheck $check): array
    {
        return self::resolve($group, $check)[0] ?? [];
    }

    /**
     * The validated chain of the group's newest handoff check on HEAD, with its carry recorded; empty when no approval carries to it.
     *
     * @return list<TaskCheck>
     */
    public static function onHead(Task $group, string $head): array
    {
        $subtasks = Task::query()->where('parent_id', $group->id)->pluck('id')->all();
        $check = TaskCheck::query()->whereIn('task_id', $subtasks)->where('kind', TaskCheckKind::Handoff->value)->where('commit_sha', $head)->orderByDesc('id')->first();

        return $check instanceof TaskCheck ? self::carry($group, $check) : [];
    }

    /** @return list<TaskCheck> the validated chain, with the carry recorded on CHECK once */
    private static function carry(Task $group, TaskCheck $check): array
    {
        $resolved = self::resolve($group, $check);
        if ($resolved === null) {
            return [];
        }
        [$chain, $turn] = $resolved;
        if ($check->approval_carried_from_check_id !== $chain[1]->id) {
            self::record($group, $check, $chain[1], $turn);
        }

        return $chain;
    }

    /** @return array{0: non-empty-list<TaskCheck>, 1: Operation}|null the chain of at least two checks, and the reviewer turn that approved its last check */
    private static function resolve(Task $group, TaskCheck $check): ?array
    {
        // A carried approval is no final review (ADR 0203), and a check that did not pass takes none.
        if (self::finalReview($group) || $check->kind !== TaskCheckKind::Handoff || $check->status !== TaskCheckStatus::Passed || $check->commit_sha === null) {
            return null;
        }
        $approvals = self::approvals($group, $check->task_id);
        if ($approvals === []) {
            return null;
        }
        $chain = [$check];
        $seen = [$check->id => true];
        $current = $check;
        // Each step reaches an older check of the subtask; the seen checks only guard against a cycle.
        while (($merge = self::merge($current)) !== null) {
            [$parent, $patch] = $merge;
            foreach ($approvals as [$turn, $approved]) {
                if ($approved->commit_sha === $parent && $approved->id < $current->id && self::patch($approved) === $patch) {
                    return [[...$chain, $approved], $turn];
                }
            }
            // No approval of the parent commit: a check of it with its own facts and the same task diff carries in turn.
            $next = TaskCheck::query()->where('task_id', $check->task_id)->where('kind', TaskCheckKind::Handoff->value)->where('id', '<', $current->id)
                ->where('commit_sha', $parent)->where('status', TaskCheckStatus::Passed->value)->orderByDesc('id')->get()
                ->first(static fn (TaskCheck $candidate): bool => self::patch($candidate) === $patch);
            if (! $next instanceof TaskCheck || isset($seen[$next->id])) {
                return null;
            }
            $seen[$next->id] = true;
            $chain[] = $next;
            $current = $next;
        }

        return null;
    }

    /**
     * The approved side of CHECK's clean merge, and the task diff's patch-id: one parent the default head does not hold, the other one it
     * holds, with Git's own merge tree and no tree change of the wrapper. Null when CHECK's own facts are no such merge.
     *
     * @return array{0: string, 1: string}|null
     */
    private static function merge(TaskCheck $check): ?array
    {
        $facts = $check->merge_facts;
        if ($check->status !== TaskCheckStatus::Passed || $check->commit_sha === null || ! is_array($facts)) {
            return null;
        }
        $listed = is_array($facts['parents'] ?? null) ? $facts['parents'] : [];
        $parents = array_values(array_filter($listed, is_string(...)));
        $held = is_array($facts['default_parents'] ?? null) ? $facts['default_parents'] : [];
        $patch = self::patch($check);
        if (count($listed) !== 2 || count($parents) !== 2 || ($facts['git_merge'] ?? null) !== true || ($facts['tree_changed'] ?? null) !== false || $patch === null) {
            return null;
        }
        $outside = array_values(array_filter($parents, static fn (string $parent): bool => ! in_array($parent, $held, true)));

        return count($outside) === 1 && $outside[0] !== $check->commit_sha ? [$outside[0], $patch] : null;
    }

    /** The patch-id that CHECK's own merge facts recorded; never another check's. */
    private static function patch(TaskCheck $check): ?string
    {
        $patch = is_array($check->merge_facts) ? $check->merge_facts['patch_id'] ?? null : null;

        return is_string($patch) ? $patch : null;
    }

    /**
     * The approvals that may carry, newest first: each a reviewer turn of the subtask that ended done with an accepted `approve` review
     * receipt, and the check it reviewed (its `check` input), which holds that receipt. Any receipt that is not `approve`, or a review row
     * rejected as `no_receipt`, accepted for the subtask after an approval's receipt kills that approval, whatever the turn's end and
     * whichever check it was on. Receipts are ordered by their turn: a turn's last post is its receipt.
     *
     * @return list<array{0: Operation, 1: TaskCheck}>
     */
    private static function approvals(Task $group, int $subtask): array
    {
        $verdicts = [];
        foreach (TaskCheck::query()->where('task_id', $subtask)->whereNotNull('review_receipt_operation_id')->get() as $check) {
            $verdicts[] = [(int) $check->review_receipt_operation_id, ($check->review_receipt['verdict'] ?? null) === self::Approve, $check];
        }
        foreach (TaskHandoff::query()->where('task_id', $subtask)->where('type', TaskHandoffType::Review->value)->whereNotNull('operation_id')->get() as $row) {
            $verdicts[] = [(int) $row->operation_id, ! $row->rejected && ($row->receipt['verdict'] ?? null) === self::Approve, null];
        }
        $rejected = max([0, ...array_map(static fn (array $verdict): int => $verdict[0], array_filter($verdicts, static fn (array $verdict): bool => ! $verdict[1]))]);
        $approvals = [];
        foreach ($verdicts as [$id, $approve, $check]) {
            if (! $approve || ! $check instanceof TaskCheck || $id <= $rejected) {
                continue;
            }
            $turn = Operation::query()->where('kind', OperationKinds::TasksCopyTurn)->where('target_type', OperationKinds::TaskGroupTarget)->where('target_id', $group->id)
                ->whereKey($id)->first();
            $accepted = ! $group->handoffs_gated || TaskHandoff::query()->where('operation_id', $id)->where('type', TaskHandoffType::Review->value)->where('rejected', false)->exists();
            if ($turn instanceof Operation && $accepted && ($turn->input['role'] ?? null) === TaskThreadRole::Reviewer->value && ($turn->input['subtask'] ?? null) === $subtask
                && ($turn->input['check'] ?? null) === $check->id && ($turn->input['candidate'] ?? null) === $check->commit_sha
                && $turn->status === OperationStatus::Succeeded && ($turn->result['state'] ?? null) === AgentThreadState::Done->value
                && $check->status === TaskCheckStatus::Passed) {
                $approvals[$id] = [$turn, $check];
            }
        }
        krsort($approvals);

        return array_values($approvals);
    }

    private static function finalReview(Task $group): bool
    {
        return Task::query()->where('parent_id', $group->id)->where('type', TaskType::FinalReview->value)->exists();
    }

    /**
     * The check's review state names its source; unless a reviewer sent its own, it takes the pull request text that the approving turn
     * sent, when it sent any (publication still needs it). Activity names both checks and both commits.
     */
    private static function record(Task $group, TaskCheck $check, TaskCheck $source, Operation $turn): void
    {
        $text = TaskCheck::query()->where('pr_text_operation_id', $turn->id)->whereNotNull('pr_title')->whereNotNull('pr_body')->orderByDesc('id')->first();
        DB::transaction(static function () use ($group, $check, $source, $turn, $text): void {
            $check->update([
                'approval_carried_from_check_id' => $source->id,
                ...($check->pr_text_operation_id === null && $text instanceof TaskCheck ? ['pr_title' => $text->pr_title, 'pr_body' => $text->pr_body, 'pr_text_operation_id' => $turn->id] : []),
            ]);
            $facts = $check->merge_facts ?? [];
            Activity::query()->create([
                'log_name' => 'tasks',
                'description' => self::Activity,
                'subject_type' => Task::class, 'subject_id' => $group->id,
                'properties' => [
                    'task_group_id' => $group->id, 'check_id' => $check->id, 'commit' => $check->commit_sha,
                    'source_check_id' => $source->id, 'source_commit' => $source->commit_sha, 'review_operation_id' => $turn->id,
                    'merge' => $facts['wrapped'] ?? null, 'parents' => $facts['parents'] ?? null, 'default_commit' => $facts['default_commit'] ?? null,
                    'patch_id' => $facts['patch_id'] ?? null, 'source_patch_id' => $source->merge_facts['patch_id'] ?? null,
                ],
                'request_id' => (string) Str::uuid(), 'command' => 'task:check', 'status' => 'completed',
            ]);
        });
    }
}
