<?php

declare(strict_types=1);

namespace App\Http\Requests\Tasks;

use App\Actions\Tasks\CreateTaskGroupAction;
use App\Data\Tasks\TaskInputData;
use App\Domain\Projects\ProjectSourceAccess;
use App\Domain\Shared\StoredInteger;
use App\Domain\Tasks\DeliverablePathChecker;
use App\Domain\Tasks\DeliverablePathRepository;
use App\Domain\Tasks\TaskGroupGuard;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskReviewBase;
use App\Domain\Tasks\TaskStatus;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Validation\Validator;

trait ValidatesDeliverablePaths
{
    /** @return list<callable(Validator): void> */
    public function after(): array
    {
        return [function (Validator $validator): void {
            if ($validator->errors()->isNotEmpty()) {
                return;
            }
            $data = $validator->getData();
            $group = $this->route('task');
            if ($group instanceof Task && $group->parent_id !== null) {
                $group = $group->parent;
            } elseif ($this->has('parent_id')) {
                $group = Task::topLevel()->find($this->input('parent_id'));
            }
            $task = $this->route('task');
            if ($task instanceof Task && $task->parent_id === null) {
                // A task with no subtask corrects the deliverables of its work row.
                $task = $task->work()->first();
            }
            if ($task instanceof Task && ($task->status !== TaskStatus::Todo || ! $group instanceof Task || $task->parent_id !== $group->id)) {
                return;
            }
            $project = $group instanceof Task ? $group->project : Project::query()->find($data['project_id'] ?? null);
            if (! $project instanceof Project || (! $group instanceof Task && $project->source_access === ProjectSourceAccess::GhCli)) {
                return;
            }
            $lists = [];
            if ($group instanceof Task) {
                if (! array_key_exists('deliverables', $data) || $data['deliverables'] === []) {
                    return;
                }
                $lists['deliverables'] = $data['deliverables'];
                if (! $task instanceof Task) {
                    $lastPosition = $group->tasks()->max('position');
                    $task = new Task(['parent_id' => $group->id, 'position' => ($lastPosition === null ? 0 : StoredInteger::from($lastPosition)) + 1]);
                    $task->id = PHP_INT_MAX;
                    $task->setRelation('parent', $group);
                }
                $commit = TaskReviewBase::commit($task);
            } else {
                // A create in todo meets the rule of a task that leaves backlog before any repository read.
                if (($data['status'] ?? null) === TaskGroupStatus::Todo->value) {
                    TaskGroupGuard::leavesBacklog(
                        is_string($data['brief'] ?? null) ? $data['brief'] : '',
                        array_key_exists('deliverables', $data) ? CreateTaskRequest::deliverables($data['deliverables']) : null,
                        CreateTaskGroupAction::shape(array_values(array_map(TaskInputData::from(...), $data['subtasks'] ?? []))),
                    );
                }
                if (($data['deliverables'] ?? []) !== []) {
                    $lists['deliverables'] = $data['deliverables'];
                }
                foreach ($data['subtasks'] ?? [] as $index => $input) {
                    if (($input['deliverables'] ?? []) !== []) {
                        $lists["subtasks.{$index}.deliverables"] = $input['deliverables'];
                    }
                }
                $commit = '';
            }
            if ($lists === [] || ! array_any($lists, static fn (array $list): bool => array_any($list, static fn (array $item): bool => (($item['type'] ?? null) === 'file' && ($item['change'] ?? null) !== 'created') || ($item['paths'] ?? []) !== []))) {
                return;
            }
            $kind = $commit === '' ? 'provisional' : 'resolved';
            if ($commit === '') {
                $commit = app(DeliverablePathRepository::class)->defaultBranchCommit($project);
            }
            foreach ($lists as $prefix => $deliverables) {
                foreach (app(DeliverablePathChecker::class)->check($project, $deliverables, $commit, $kind) as $field => $message) {
                    $validator->errors()->add("{$prefix}.{$field}", $message);
                }
            }
        }];
    }
}
