<?php

declare(strict_types=1);

namespace App\Domain\Tasks;

use App\Data\Tasks\TaskTodoReadinessData;
use App\Data\Tasks\TaskTodoReadinessIssueData;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Task;
use Illuminate\Support\Collection;

/**
 * The one mechanical contract for leaving `backlog`, adding/updating `todo` subtasks outside `backlog`,
 * and reporting `todo_readiness` on `backlog` groups (docs/reference/tasks.md#todo-brief-contract).
 */
final class TaskBriefContract
{
    /** Concise template returned in 422 details so any caller can fix a brief in one retry. */
    public const string RequiredTemplate = "**Problem:**\n- What is broken or needed, with evidence.\n\n**Expected outcome:**\n- Observable result when done.\n\n**Guardrails:**\n- Decided: key choice. Must hold: invariant. Out of scope: exclusions.\n\nOptional **Proof:** (when no command deliverable is possible):\n- Manual verification steps.\n\nSubtask briefs (2+ subtasks): **Slice:** One-line scope of this subtask.";

    /** @var array<string, string> */
    private const array RequiredGroupSections = [
        'problem' => 'Problem',
        'expected outcome' => 'Expected outcome',
        'guardrails' => 'Guardrails',
    ];

    /**
     * Enforces the full contract when a task group leaves `backlog` (create in `todo`, `backlog -> todo`,
     * or maintenance admission). Shape checks run first so existing codes and precedence never change.
     *
     * @param  list<array<string, mixed>|TaskDeliverable>|null  $ownDeliverables  non-null for a task with no subtask
     * @param  array<string, array{brief: string, deliverables: list<array<string, mixed>|TaskDeliverable>, open?: bool}>  $subtasks  keyed by display label, in position order
     */
    public static function assertLeavesBacklog(string $groupBrief, ?array $ownDeliverables, array $subtasks): void
    {
        self::assertShape($ownDeliverables, $subtasks);

        $openSubtasks = self::openSubtasks($subtasks);
        $briefIssues = self::groupBriefIssues($groupBrief);
        if ($ownDeliverables === null) {
            foreach ($openSubtasks as $label => $subtask) {
                array_push($briefIssues, ...self::subtaskBriefIssues($label, $subtask['brief']));
            }
        }
        if ($briefIssues !== []) {
            throw self::briefInvalid($briefIssues);
        }

        if (! self::hasValidProofSection($groupBrief)) {
            if ($ownDeliverables !== null) {
                if (! self::hasCommandDeliverable($ownDeliverables)) {
                    throw self::commandDeliverableRequired(
                        'A task leaving backlog needs at least one command deliverable, unless the group brief includes a non-empty Proof section with a list item.',
                        ['Task deliverables include no command deliverable and the group brief has no Proof section with a list item.'],
                    );
                }

                return;
            }

            $missingCommand = [];
            foreach ($openSubtasks as $label => $subtask) {
                if (! self::hasCommandDeliverable($subtask['deliverables'])) {
                    $missingCommand[] = $label;
                }
            }
            if ($missingCommand !== []) {
                throw self::commandDeliverableRequired(
                    'Every subtask needs at least one command deliverable before leaving backlog, unless the group brief includes a non-empty Proof section with a list item.',
                    array_map(
                        static fn (string $label): string => "Subtask {$label} has no command deliverable and the group brief has no Proof section with a list item.",
                        $missingCommand,
                    ),
                    $missingCommand,
                );
            }
        }
    }

    /**
     * Evaluates all readiness checks for a `backlog` group model without issuing extra queries.
     * Callers must ensure `$group->tasks` is already loaded.
     */
    public static function readinessForModel(Task $group): TaskTodoReadinessData
    {
        [$ownDeliverables, $subtasks] = self::fromRows($group->tasks);

        return self::readiness($group->brief, $ownDeliverables, $subtasks);
    }

    /**
     * Evaluates all readiness checks in deterministic order so `ready === true` guarantees `assertLeavesBacklog()` passes.
     *
     * @param  list<array<string, mixed>|TaskDeliverable>|null  $ownDeliverables
     * @param  array<string, array{brief: string, deliverables: list<array<string, mixed>|TaskDeliverable>, open?: bool}>  $subtasks
     */
    public static function readiness(string $groupBrief, ?array $ownDeliverables, array $subtasks): TaskTodoReadinessData
    {
        $issues = [];

        try {
            self::assertShape($ownDeliverables, $subtasks);
        } catch (ResourceOperationException $exception) {
            $issues[] = new TaskTodoReadinessIssueData($exception->errorCode, self::issueMessageWithSubtasks($exception));
        }

        $openSubtasks = self::openSubtasks($subtasks);
        $briefIssues = self::groupBriefIssues($groupBrief);
        if ($ownDeliverables === null && count($subtasks) >= 2) {
            foreach ($openSubtasks as $label => $subtask) {
                array_push($briefIssues, ...self::subtaskBriefIssues($label, $subtask['brief']));
            }
        }
        foreach ($briefIssues as $message) {
            $issues[] = new TaskTodoReadinessIssueData('tasks.brief_invalid', $message);
        }

        if (! self::hasValidProofSection($groupBrief)) {
            if ($ownDeliverables !== null && $ownDeliverables !== [] && ! self::hasCommandDeliverable($ownDeliverables)) {
                $issues[] = new TaskTodoReadinessIssueData(
                    'tasks.command_deliverable_required',
                    'Task deliverables include no command deliverable and the group brief has no Proof section with a list item.',
                );
            } elseif ($ownDeliverables === null) {
                foreach ($openSubtasks as $label => $subtask) {
                    if ($subtask['deliverables'] !== [] && ! self::hasCommandDeliverable($subtask['deliverables'])) {
                        $issues[] = new TaskTodoReadinessIssueData(
                            'tasks.command_deliverable_required',
                            "Subtask {$label} has no command deliverable and the group brief has no Proof section with a list item.",
                        );
                    }
                }
            }
        }

        return new TaskTodoReadinessData(
            ready: $issues === [],
            issues: $issues,
            warnings: TaskBriefLinter::lint($groupBrief, $ownDeliverables, $openSubtasks),
        );
    }

    /**
     * Enforces the subtask contract when adding a subtask to a group that has already left `backlog`.
     *
     * @param  list<array<string, mixed>|TaskDeliverable>  $deliverables
     */
    public static function assertAddedSubtask(string $groupBrief, string $subtaskLabel, string $subtaskBrief, array $deliverables): void
    {
        if ($deliverables === []) {
            throw TaskGroupGuard::deliverablesRequired();
        }

        self::assertSubtaskBrief($subtaskLabel, $subtaskBrief);
        self::assertSubtaskDeliverables($groupBrief, $subtaskLabel, $deliverables);
    }

    /**
     * Enforces the subtask brief contract (`Slice` section + no `<Owner:` marker) on a `todo` subtask outside `backlog`.
     */
    public static function assertSubtaskBrief(string $subtaskLabel, string $subtaskBrief): void
    {
        $issues = self::subtaskBriefIssues($subtaskLabel, $subtaskBrief);
        if ($issues !== []) {
            throw self::briefInvalid($issues);
        }
    }

    /**
     * Enforces non-empty deliverables and `command`-or-`Proof` on a `todo` subtask (or standalone `work`) outside `backlog`.
     *
     * @param  list<array<string, mixed>|TaskDeliverable>  $deliverables
     */
    public static function assertSubtaskDeliverables(string $groupBrief, ?string $subtaskLabel, array $deliverables): void
    {
        if ($deliverables === []) {
            throw TaskGroupGuard::deliverablesRequired();
        }

        if (self::hasValidProofSection($groupBrief) || self::hasCommandDeliverable($deliverables)) {
            return;
        }

        if ($subtaskLabel === null) {
            throw self::commandDeliverableRequired(
                'A task outside backlog needs at least one command deliverable, unless the group brief includes a non-empty Proof section with a list item.',
                ['Task deliverables include no command deliverable and the group brief has no Proof section with a list item.'],
            );
        }

        throw self::commandDeliverableRequired(
            'A subtask of a group outside backlog needs at least one command deliverable, unless the group brief includes a non-empty Proof section with a list item.',
            ["Subtask {$subtaskLabel} has no command deliverable and the group brief has no Proof section with a list item."],
            [$subtaskLabel],
        );
    }

    /**
     * Extracts the own deliverables (or null) and ordered subtasks map from stored child rows of a task group.
     *
     * @param  Collection<int, Task>  $rows
     * @return array{0: list<TaskDeliverable>|null, 1: array<string, array{brief: string, deliverables: list<TaskDeliverable>, open: bool}>}
     */
    public static function fromRows(Collection $rows): array
    {
        $work = $rows->first(static fn (Task $task): bool => $task->type === TaskType::Work);
        $subtasks = [];
        foreach ($rows->reject(static fn (Task $task): bool => $task->type === TaskType::Work)->sortBy('position') as $task) {
            $subtasks['#'.$task->id.' "'.$task->title.'"'] = [
                'brief' => $task->brief,
                'deliverables' => $task->deliverableList(),
                'open' => self::isOpenSubtaskStatus($task->status),
            ];
        }

        return [$work instanceof Task ? $work->deliverableList() : null, $subtasks];
    }

    /**
     * @param  list<array<string, mixed>|TaskDeliverable>|null  $ownDeliverables
     * @param  array<string, array{brief: string, deliverables: list<array<string, mixed>|TaskDeliverable>, open?: bool}>  $subtasks
     */
    private static function assertShape(?array $ownDeliverables, array $subtasks): void
    {
        if ($ownDeliverables !== null) {
            if ($ownDeliverables === []) {
                throw TaskGroupGuard::ownDeliverablesMissing();
            }

            return;
        }
        if ($subtasks === []) {
            throw TaskGroupGuard::noSubtasks();
        }
        if (count($subtasks) === 1) {
            throw TaskGroupGuard::oneSubtask();
        }
        $openSubtasks = self::openSubtasks($subtasks);
        if ($openSubtasks === []) {
            throw new ResourceOperationException(
                errorCode: 'tasks.no_open_subtasks',
                message: __('A task group needs at least one open subtask before moving to todo.'),
                status: 422,
            );
        }
        $missing = [];
        foreach ($openSubtasks as $label => $subtask) {
            if ($subtask['deliverables'] === []) {
                $missing[] = (string) $label;
            }
        }
        if ($missing !== []) {
            throw TaskGroupGuard::deliverablesMissing($missing);
        }
    }

    private static function isOpenSubtaskStatus(TaskStatus|TaskGroupStatus $status): bool
    {
        return ! in_array($status, [TaskStatus::Completed, TaskStatus::Cancelled], true);
    }

    /**
     * @param  array<string, array{brief: string, deliverables: list<array<string, mixed>|TaskDeliverable>, open?: bool}>  $subtasks
     * @return array<string, array{brief: string, deliverables: list<array<string, mixed>|TaskDeliverable>, open?: bool}>
     */
    private static function openSubtasks(array $subtasks): array
    {
        return array_filter(
            $subtasks,
            static fn (array $subtask): bool => $subtask['open'] ?? true,
        );
    }

    /** @return list<string> */
    private static function groupBriefIssues(string $brief): array
    {
        $sections = self::parseSections($brief);
        $issues = [];

        foreach (self::RequiredGroupSections as $key => $display) {
            if (! isset($sections[$key])) {
                $issues[] = "Group brief is missing required section: {$display} (use **{$display}:** or ## {$display} with at least one bullet or numbered list item).";
            } elseif (! $sections[$key]['hasListItem']) {
                $issues[] = "Group brief section {$display} must contain at least one bullet (- / *) or numbered (1. ) list item.";
            }
        }

        if (self::hasOwnerMarker($brief)) {
            $issues[] = 'Group brief contains an unresolved <Owner: question marker.';
        }

        return $issues;
    }

    /** @return list<string> */
    private static function subtaskBriefIssues(string $label, string $brief): array
    {
        $sections = self::parseSections($brief);
        $issues = [];

        if (! isset($sections['slice']) || ! $sections['slice']['hasContent']) {
            $issues[] = "Subtask {$label} brief must include a non-empty Slice section (**Slice:** or ## Slice).";
        }

        if (self::hasOwnerMarker($brief)) {
            $issues[] = "Subtask {$label} brief contains an unresolved <Owner: question marker.";
        }

        return $issues;
    }

    private static function hasValidProofSection(string $groupBrief): bool
    {
        $sections = self::parseSections($groupBrief);

        return isset($sections['proof']) && $sections['proof']['hasListItem'];
    }

    private static function hasOwnerMarker(string $brief): bool
    {
        return preg_match('/<owner:/i', $brief) === 1;
    }

    /** @param  list<array<string, mixed>|TaskDeliverable>  $deliverables */
    private static function hasCommandDeliverable(array $deliverables): bool
    {
        foreach ($deliverables as $deliverable) {
            if ($deliverable instanceof TaskDeliverable) {
                if ($deliverable->type === TaskDeliverableType::Command) {
                    return true;
                }

                continue;
            }

            if (($deliverable['type'] ?? null) === TaskDeliverableType::Command->value) {
                return true;
            }
        }

        return false;
    }

    /**
     * Parses start-of-line Markdown headings (`## Name`) and bold headings (`**Name:**` / `**Name**:`),
     * ignoring lines inside fenced code blocks when detecting headings and list items.
     *
     * @return array<string, array{hasContent: bool, hasListItem: bool}>
     */
    private static function parseSections(string $brief): array
    {
        $lines = preg_split('/\R/u', $brief);
        if ($lines === false) {
            return [];
        }

        $seen = [];
        $hasContent = [];
        $hasListItem = [];
        $stack = [];
        $fenceChar = null;
        $fenceLength = 0;

        foreach ($lines as $line) {
            if ($fenceChar !== null) {
                if (preg_match('/^[ \t]*'.preg_quote($fenceChar, '/').'{'.$fenceLength.',}[ \t]*$/u', $line) === 1) {
                    $fenceChar = null;
                    $fenceLength = 0;

                    continue;
                }
                if ($stack !== [] && trim($line) !== '') {
                    foreach ($stack as $active) {
                        $hasContent[$active['name']] = true;
                    }
                }

                continue;
            }

            if (preg_match('/^[ \t]*(`{3,}|~{3,})/u', $line, $fenceMatch) === 1) {
                $fenceChar = $fenceMatch[1][0];
                $fenceLength = strlen($fenceMatch[1]);

                continue;
            }

            $heading = self::matchHeading($line);
            if ($heading !== null) {
                if ($heading['level'] === 0) {
                    $stack = [];
                } else {
                    while ($stack !== [] && ($stack[array_key_last($stack)]['level'] === 0 || $stack[array_key_last($stack)]['level'] >= $heading['level'])) {
                        array_pop($stack);
                    }
                }
                $name = $heading['name'];
                $stack[] = ['name' => $name, 'level' => $heading['level']];
                $seen[$name] = true;
                $hasContent[$name] ??= false;
                $hasListItem[$name] ??= false;
                if ($heading['inline'] !== '') {
                    foreach ($stack as $active) {
                        $hasContent[$active['name']] = true;
                    }
                }

                continue;
            }

            if ($stack === []) {
                continue;
            }

            if (trim($line) !== '') {
                foreach ($stack as $active) {
                    $hasContent[$active['name']] = true;
                }
            }
            if (preg_match('/^[ \t]*(?:[-*][ \t]+\S|\d+\.[ \t]+\S)/u', $line) === 1) {
                foreach ($stack as $active) {
                    $hasListItem[$active['name']] = true;
                }
            }
        }

        $sections = [];
        foreach (array_keys($seen) as $name) {
            $sections[$name] = [
                'hasContent' => $hasContent[$name] ?? false,
                'hasListItem' => $hasListItem[$name] ?? false,
            ];
        }

        return $sections;
    }

    /** @return array{name: string, inline: string, level: int}|null */
    private static function matchHeading(string $line): ?array
    {
        if (preg_match('/^[ \t]*(#{1,6})[ \t]+(.+?)[ \t]*$/u', $line, $match) === 1) {
            $level = strlen($match[1]);
            $raw = trim((string) preg_replace('/[ \t]+#+$/u', '', $match[2]));
            if ($raw === '') {
                return null;
            }
            $colon = strpos($raw, ':');
            if ($colon !== false) {
                $name = self::normalizeHeadingName(substr($raw, 0, $colon));
                $inline = trim(substr($raw, $colon + 1));
            } else {
                $name = self::normalizeHeadingName($raw);
                $inline = '';
            }

            return $name === '' ? null : ['name' => $name, 'inline' => $inline, 'level' => $level];
        }

        if (preg_match('/^[ \t]*\*\*([^*\r\n]+?)(?::\*\*|\*\*:)(?:[ \t]+(.*))?[ \t]*$/u', $line, $match) === 1) {
            $name = self::normalizeHeadingName($match[1]);
            $inline = trim($match[2] ?? '');

            return $name === '' ? null : ['name' => $name, 'inline' => $inline, 'level' => 0];
        }

        return null;
    }

    private static function normalizeHeadingName(string $name): string
    {
        return strtolower(trim((string) preg_replace('/\s+/u', ' ', $name)));
    }

    /** @param  list<string>  $issues */
    private static function briefInvalid(array $issues): ResourceOperationException
    {
        return new ResourceOperationException(
            errorCode: 'tasks.brief_invalid',
            message: __('The task brief does not meet the todo brief contract.'),
            status: 422,
            details: [
                'issues' => $issues,
                'required_template' => self::RequiredTemplate,
            ],
        );
    }

    /**
     * @param  list<string>  $issues
     * @param  list<string>  $subtasks
     */
    private static function commandDeliverableRequired(string $message, array $issues, array $subtasks = []): ResourceOperationException
    {
        $details = [
            'issues' => $issues,
            'required_template' => self::RequiredTemplate,
        ];
        if ($subtasks !== []) {
            $details['subtasks'] = implode(', ', $subtasks);
        }

        return new ResourceOperationException(
            errorCode: 'tasks.command_deliverable_required',
            message: __($message),
            status: 422,
            details: $details,
        );
    }

    private static function issueMessageWithSubtasks(ResourceOperationException $exception): string
    {
        $subtasks = $exception->details['subtasks'] ?? null;

        return is_string($subtasks) && $subtasks !== ''
            ? $exception->getMessage().' Missing: '.$subtasks.'.'
            : $exception->getMessage();
    }
}
