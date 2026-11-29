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
 * of its subtask only when that check's commit wraps a clean Git merge of an approved commit with a commit on the default branch, adds no
 * tree change, and the task's diff against the default branch has the patch-id that the approved commit's check recorded. A commit is
 * approved by the newest reviewer turn on it, whichever check of it that turn reviewed, when that turn's review receipt is an accepted
 * `approve`; a commit with no review takes the carry of its own merge in turn. Completion, publish (TaskHandoffs, TaskGroupDone), the
 * merge round, the merge evidence and the work's review read this one chain, so none of them disagree.
 */
final class TaskApprovalCarry
{
    public const string Activity = 'approval carried';

    private const string Approve = 'approve';

    private const string Reject = 'reject';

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

    /** @return array{0: non-empty-list<TaskCheck>, 1: Operation}|null the chain of at least two checks, and the reviewer turn that approved its last commit */
    private static function resolve(Task $group, TaskCheck $check): ?array
    {
        // A carried approval is no final review (ADR 0203), and a check that did not pass, or that a reviewer rejected, takes none.
        if (self::finalReview($group) || $check->kind !== TaskCheckKind::Handoff || $check->status !== TaskCheckStatus::Passed || $check->commit_sha === null
            || self::verdict($group, $check->task_id, $check->commit_sha)[0] !== null) {
            return null;
        }
        $chain = [$check];
        $seen = [$check->commit_sha => true];
        $current = $check;
        // Each step reaches an older commit of the subtask; the seen commits only guard against a cycle.
        while (($source = self::step($current)) instanceof TaskCheck) {
            $sha = (string) $source->commit_sha;
            if (isset($seen[$sha])) {
                return null;
            }
            $seen[$sha] = true;
            $chain[] = $source;
            [$verdict, $turn] = self::verdict($group, $source->task_id, $sha);
            if ($verdict === self::Approve && $turn instanceof Operation) {
                return [$chain, $turn];
            }
            if ($verdict === self::Reject) {
                return null;
            }
            $current = $source;
        }

        return null;
    }

    /**
     * The check of the approved side of CHECK's clean merge: its commit is one parent, the default head holds the other, and some passed
     * handoff check of that commit recorded the same task diff. Null when CHECK's facts are no clean merge.
     */
    private static function step(TaskCheck $check): ?TaskCheck
    {
        $facts = $check->merge_facts;
        if ($check->status !== TaskCheckStatus::Passed || $check->commit_sha === null || ! is_array($facts)) {
            return null;
        }
        $listed = is_array($facts['parents'] ?? null) ? $facts['parents'] : [];
        $parents = array_values(array_filter($listed, is_string(...)));
        $held = is_array($facts['default_parents'] ?? null) ? $facts['default_parents'] : [];
        $patch = $facts['patch_id'] ?? null;
        if (count($listed) !== 2 || count($parents) !== 2 || ($facts['git_merge'] ?? null) !== true || ($facts['tree_changed'] ?? null) !== false || ! is_string($patch)) {
            return null;
        }
        foreach ([[$parents[0], $parents[1]], [$parents[1], $parents[0]]] as [$approved, $main]) {
            if (! in_array($main, $held, true) || in_array($approved, $held, true)) {
                continue;
            }
            $source = TaskCheck::query()->where('task_id', $check->task_id)->where('kind', TaskCheckKind::Handoff->value)->where('id', '<', $check->id)
                ->where('commit_sha', $approved)->where('status', TaskCheckStatus::Passed->value)->orderByDesc('id')->get()
                ->first(static fn (TaskCheck $candidate): bool => is_array($candidate->merge_facts) && ($candidate->merge_facts['patch_id'] ?? null) === $patch);
            if ($source instanceof TaskCheck) {
                return $source;
            }
        }

        return null;
    }

    /**
     * How the newest reviewer turn of the subtask that ended done on COMMIT judged it, whichever check of that commit it reviewed:
     * approve when its review receipt is an accepted `approve`, reject for any other receipt, none, or a rejected review row
     * (`no_receipt`), and null when no reviewer turn ended on the commit. Pull request text alone is no approval.
     *
     * @return array{0: string|null, 1: Operation|null}
     */
    private static function verdict(Task $group, int $subtask, string $commit): array
    {
        $turn = Operation::query()->where('kind', OperationKinds::TasksCopyTurn)->where('target_type', OperationKinds::TaskGroupTarget)->where('target_id', $group->id)
            ->where('input->role', TaskThreadRole::Reviewer->value)->where('input->subtask', $subtask)->where('input->candidate', $commit)
            ->where('status', OperationStatus::Succeeded->value)->where('result->state', AgentThreadState::Done->value)->orderByDesc('id')->first();
        if (! $turn instanceof Operation) {
            return [null, null];
        }
        if ($group->handoffs_gated) {
            $row = TaskHandoff::query()->where('operation_id', $turn->id)->where('type', TaskHandoffType::Review->value)->first();
            $approved = $row instanceof TaskHandoff && ! $row->rejected && ($row->receipt['verdict'] ?? null) === self::Approve;
        } else {
            $receipt = TaskCheck::query()->where('review_receipt_operation_id', $turn->id)->first()?->review_receipt;
            $approved = ($receipt['verdict'] ?? null) === self::Approve;
        }

        return [$approved ? self::Approve : self::Reject, $turn];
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
