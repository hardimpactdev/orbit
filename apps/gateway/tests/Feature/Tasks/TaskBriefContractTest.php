<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Domain\Tasks\TaskBriefContract;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskStatus;
use App\Models\Node;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway',
        'status' => 'active',
        'platform' => 'linux',
        'public_ssh_host' => '10.44.0.2',
        'wireguard_ip' => '10.44.0.2',
        'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.2']);
    app(TaskExtensionState::class)->enable();
    $this->project = Project::query()->create([
        'name' => 'app',
        'slug' => 'app',
        'repository_url' => 'https://github.com/example/app.git',
        'default_branch' => 'main',
        'root' => 'public',
    ]);
});

function validBoldBrief(bool $withProof = false): string
{
    $brief = <<<'MARKDOWN'
**Problem:**
- Queue retries drop metadata on transient failure.

**Expected outcome:**
- Retried jobs preserve correlation metadata end to end.

**Guardrails:**
- Decided: keep the existing queue driver.
- Must hold: zero schema changes for callers.
MARKDOWN;

    if ($withProof) {
        $brief .= "\n\n**Proof:**\n- Reviewer confirms manual verification steps and attached logs.";
    }

    return $brief;
}

function validHeadingBrief(bool $withProof = false): string
{
    $brief = <<<'MARKDOWN'
## problem
* Queue retries drop metadata on transient failure.

### Expected Outcome
1. Retried jobs preserve correlation metadata end to end.

## GUARDRAILS
- Out of scope: changing retry backoff timings.
MARKDOWN;

    if ($withProof) {
        $brief .= "\n\n### Proof\n1. Reviewer checks visual diff across phone and desktop screenshots.";
    }

    return $brief;
}

/** @return list<array<string, string>> */
function commandDeliverables(): array
{
    return [[
        'id' => 'tests',
        'type' => 'command',
        'description' => 'Feature test suite passes.',
        'command' => 'vendor/bin/pest tests/Feature/QueueTest.php',
        'directory' => 'apps/gateway',
    ]];
}

/** @return list<array<string, string>> */
function reviewOnlyDeliverables(): array
{
    return [[
        'id' => 'verdict',
        'type' => 'review',
        'description' => 'Reviewer confirms the outcome.',
    ]];
}

describe('todo_readiness on backlog tasks', function (): void {
    it('returns ready false with accurate issues on backlog create, update, and show, then ready true once fixed and null after moving to todo', function (): void {
        $created = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Fix retry metadata',
            'brief' => 'Quick backlog capture.',
        ])->assertCreated();

        $id = $created->json('data.id');
        $created->assertJsonPath('data.status', 'backlog')
            ->assertJsonPath('data.todo_readiness.ready', false);

        $codes = array_column($created->json('data.todo_readiness.issues'), 'code');
        expect($codes)->toContain('tasks.no_subtasks')
            ->toContain('tasks.brief_invalid');

        $this->getJson("/api/v1/tasks/{$id}")
            ->assertOk()
            ->assertJsonPath('data.todo_readiness.ready', false);

        // Add review-only deliverables: shape passes, but brief + command deliverable still fail.
        $withReview = $this->patchJson("/api/v1/tasks/{$id}", [
            'deliverables' => reviewOnlyDeliverables(),
        ])->assertOk();
        $reviewCodes = array_column($withReview->json('data.todo_readiness.issues'), 'code');
        expect($withReview->json('data.todo_readiness.ready'))->toBeFalse()
            ->and($reviewCodes)->not->toContain('tasks.no_subtasks')
            ->toContain('tasks.brief_invalid')
            ->toContain('tasks.command_deliverable_required');

        // Fix brief without Proof: only command deliverable issue remains.
        $withBrief = $this->patchJson("/api/v1/tasks/{$id}", [
            'brief' => validBoldBrief(),
        ])->assertOk();
        expect($withBrief->json('data.todo_readiness.ready'))->toBeFalse()
            ->and(array_column($withBrief->json('data.todo_readiness.issues'), 'code'))
            ->toBe(['tasks.command_deliverable_required']);

        // Add command deliverable: now ready in backlog.
        $ready = $this->patchJson("/api/v1/tasks/{$id}", [
            'deliverables' => commandDeliverables(),
        ])->assertOk();
        $ready->assertJsonPath('data.todo_readiness.ready', true)
            ->assertJsonPath('data.todo_readiness.issues', []);

        $this->getJson("/api/v1/tasks/{$id}")
            ->assertOk()
            ->assertJsonPath('data.todo_readiness.ready', true)
            ->assertJsonPath('data.todo_readiness.issues', []);

        // Moving to todo succeeds and clears todo_readiness to null.
        $moved = $this->patchJson("/api/v1/tasks/{$id}", ['status' => 'todo'])->assertOk();
        $moved->assertJsonPath('data.status', 'todo')
            ->assertJsonPath('data.todo_readiness', null);

        $this->getJson("/api/v1/tasks/{$id}")
            ->assertOk()
            ->assertJsonPath('data.todo_readiness', null);
    });

    it('supports fixing the brief and moving backlog -> todo in one PATCH request', function (): void {
        $id = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Single-step transition',
            'brief' => 'Rough note.',
            'deliverables' => commandDeliverables(),
        ])->assertCreated()->json('data.id');

        $this->patchJson("/api/v1/tasks/{$id}", [
            'brief' => validBoldBrief(),
            'status' => 'todo',
        ])->assertOk()
            ->assertJsonPath('data.status', 'todo')
            ->assertJsonPath('data.todo_readiness', null);
    });
});

describe('brief structure and executable verification gate', function (): void {
    it('refuses todo create and backlog -> todo update with 422 tasks.brief_invalid and actionable details', function (string $badBrief, string $expectedIssueSubstring): void {
        $createResponse = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Invalid brief task',
            'brief' => $badBrief,
            'status' => 'todo',
            'deliverables' => commandDeliverables(),
        ]);

        $createResponse->assertStatus(422)
            ->assertJsonPath('error.code', 'tasks.brief_invalid')
            ->assertJsonPath('error.details.required_template', TaskBriefContract::RequiredTemplate);

        $issues = $createResponse->json('error.details.issues');
        expect($issues)->toBeArray()->not->toBeEmpty()
            ->and(implode("\n", $issues))->toContain($expectedIssueSubstring)
            ->and(Task::topLevel()->count())->toBe(0);

        $backlogId = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Invalid brief task',
            'brief' => $badBrief,
            'deliverables' => commandDeliverables(),
        ])->assertCreated()->json('data.id');

        $moveResponse = $this->patchJson("/api/v1/tasks/{$backlogId}", ['status' => 'todo']);
        $moveResponse->assertStatus(422)
            ->assertJsonPath('error.code', 'tasks.brief_invalid')
            ->assertJsonPath('error.details.required_template', TaskBriefContract::RequiredTemplate);
        expect(Task::topLevel()->findOrFail($backlogId)->status)->toBe(TaskGroupStatus::Backlog);
    })->with([
        'missing required sections' => ['Just a plain sentence.', 'missing required section: Problem'],
        'prose dump without list items' => [
            "**Problem:**\nThis is raw prose without bullets.\n\n**Expected outcome:**\nStill raw prose.\n\n**Guardrails:**\nNo list item here either.",
            'must contain at least one bullet',
        ],
        'bullet only inside fenced code block' => [
            "**Problem:**\n```sh\n- not a real list item\n```\n\n**Expected outcome:**\n- Real bullet.\n\n**Guardrails:**\n- Real bullet.",
            'section Problem must contain at least one bullet',
        ],
        'unresolved Owner marker uppercase' => [
            validBoldBrief()."\n\n<Owner: confirm retention window>",
            'unresolved <Owner: question marker',
        ],
        'unresolved owner marker lowercase' => [
            validBoldBrief()."\n\n<owner: should this run daily?>",
            'unresolved <Owner: question marker',
        ],
    ]);

    it('refuses multi-subtask todo admission when a subtask brief lacks Slice or has an Owner marker', function (string $badSubtaskBrief, string $expectedIssueSubstring): void {
        $payload = [
            'project_id' => $this->project->id,
            'title' => 'Split task',
            'brief' => validBoldBrief(),
            'status' => 'todo',
            'subtasks' => [
                ['title' => 'Part 1', 'brief' => '**Slice:** First vertical slice.', 'deliverables' => commandDeliverables()],
                ['title' => 'Part 2', 'brief' => $badSubtaskBrief, 'deliverables' => commandDeliverables()],
            ],
        ];

        $response = $this->postJson('/api/v1/tasks', $payload);
        $response->assertStatus(422)
            ->assertJsonPath('error.code', 'tasks.brief_invalid')
            ->assertJsonPath('error.details.required_template', TaskBriefContract::RequiredTemplate);
        expect(implode("\n", $response->json('error.details.issues')))->toContain($expectedIssueSubstring);
    })->with([
        'missing Slice section' => ['Do the second part.', 'Slice section'],
        'empty Slice section before another heading' => ["**Slice:**\n\n**Notes:**\n- Not slice content.", 'Slice section'],
        'unresolved Owner marker in subtask' => ["**Slice:** Second slice.\n<Owner: confirm flag name>", 'unresolved <Owner: question marker'],
    ]);

    it('refuses review-only deliverables without a Proof section with list items using 422 tasks.command_deliverable_required', function (string $brief): void {
        $response = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Manual-only without valid Proof',
            'brief' => $brief,
            'status' => 'todo',
            'deliverables' => reviewOnlyDeliverables(),
        ]);

        $response->assertStatus(422)
            ->assertJsonPath('error.code', 'tasks.command_deliverable_required')
            ->assertJsonPath('error.details.required_template', TaskBriefContract::RequiredTemplate);
        expect($response->json('error.details.issues'))->toBeArray()->not->toBeEmpty();
    })->with([
        'no Proof section' => [validBoldBrief()],
        'Proof section with prose only and no list item' => [validBoldBrief()."\n\n**Proof:**\nReviewer checks manually."],
    ]);

    it('admits bold headings, colon-outside bold headings, Markdown headings, Proof exemptions, and 2+ subtasks with Slice', function (array $payload): void {
        $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Valid task',
            'status' => 'todo',
            ...$payload,
        ])->assertCreated()
            ->assertJsonPath('data.status', 'todo')
            ->assertJsonPath('data.todo_readiness', null);
    })->with([
        'standalone bold headings with command' => [[
            'brief' => validBoldBrief(),
            'deliverables' => commandDeliverables(),
        ]],
        'standalone bold headings colon outside with command' => [[
            'brief' => "**Problem**:\n- Crash on empty body.\n\n**Expected outcome**:\n- Returns 422.\n\n**Guardrails**:\n- Keep existing routes.",
            'deliverables' => commandDeliverables(),
        ]],
        'standalone Markdown headings with command' => [[
            'brief' => validHeadingBrief(),
            'deliverables' => commandDeliverables(),
        ]],
        'standalone review-only with bold Proof section' => [[
            'brief' => validBoldBrief(withProof: true),
            'deliverables' => reviewOnlyDeliverables(),
        ]],
        'standalone review-only with Markdown Proof section' => [[
            'brief' => validHeadingBrief(withProof: true),
            'deliverables' => reviewOnlyDeliverables(),
        ]],
        'two subtasks with Slice and command deliverables' => [[
            'brief' => validBoldBrief(),
            'subtasks' => [
                ['title' => 'Part 1', 'brief' => '**Slice:** Add domain validator.', 'deliverables' => commandDeliverables()],
                ['title' => 'Part 2', 'brief' => "## Slice\nWire controller and tests.", 'deliverables' => commandDeliverables()],
            ],
        ]],
        'two subtasks review-only with Proof on group brief' => [[
            'brief' => validBoldBrief(withProof: true),
            'subtasks' => [
                ['title' => 'Part 1', 'brief' => '**Slice**: Verify desktop layout.', 'deliverables' => reviewOnlyDeliverables()],
                ['title' => 'Part 2', 'brief' => '### Slice: Verify mobile layout.', 'deliverables' => reviewOnlyDeliverables()],
            ],
        ]],
    ]);

    it('enforces Slice and command-or-Proof when adding or updating a todo subtask on a group outside backlog', function (): void {
        $created = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Active split task',
            'brief' => validBoldBrief(),
            'status' => 'todo',
            'subtasks' => [
                ['title' => 'Part 1', 'brief' => '**Slice:** First slice.', 'deliverables' => commandDeliverables()],
                ['title' => 'Part 2', 'brief' => '**Slice:** Second slice.', 'deliverables' => commandDeliverables()],
            ],
        ])->assertCreated();

        $groupId = $created->json('data.id');
        $subtaskId = $created->json('data.subtasks.1.id');

        // Move group to running and start subtask 1 so subtask 2 remains a todo subtask in an active group.
        Task::topLevel()->findOrFail($groupId)->update(['status' => TaskGroupStatus::Running]);
        Task::query()->findOrFail($created->json('data.subtasks.0.id'))->update(['status' => TaskStatus::Running]);

        // Adding a subtask without Slice refuses with 422 tasks.brief_invalid.
        $this->postJson('/api/v1/tasks', [
            'parent_id' => $groupId,
            'title' => 'Part 3',
            'brief' => 'No slice heading.',
            'deliverables' => commandDeliverables(),
        ])->assertStatus(422)
            ->assertJsonPath('error.code', 'tasks.brief_invalid')
            ->assertJsonPath('error.details.required_template', TaskBriefContract::RequiredTemplate);

        // Adding a subtask with Slice but review-only deliverables (group has no Proof) refuses with 422 tasks.command_deliverable_required.
        $this->postJson('/api/v1/tasks', [
            'parent_id' => $groupId,
            'title' => 'Part 3',
            'brief' => '**Slice:** Third slice.',
            'deliverables' => reviewOnlyDeliverables(),
        ])->assertStatus(422)
            ->assertJsonPath('error.code', 'tasks.command_deliverable_required')
            ->assertJsonPath('error.details.required_template', TaskBriefContract::RequiredTemplate);

        // Adding a subtask with Slice and command deliverable succeeds.
        $this->postJson('/api/v1/tasks', [
            'parent_id' => $groupId,
            'title' => 'Part 3',
            'brief' => '**Slice:** Third slice.',
            'deliverables' => commandDeliverables(),
        ])->assertCreated();

        // Updating a todo subtask brief to remove Slice refuses with 422 tasks.brief_invalid.
        $this->patchJson("/api/v1/tasks/{$subtaskId}", [
            'brief' => 'Plain brief without Slice.',
        ])->assertStatus(422)->assertJsonPath('error.code', 'tasks.brief_invalid');

        // Updating a todo subtask deliverables to review-only refuses with 422 tasks.command_deliverable_required.
        $this->patchJson("/api/v1/tasks/{$subtaskId}", [
            'deliverables' => reviewOnlyDeliverables(),
        ])->assertStatus(422)->assertJsonPath('error.code', 'tasks.command_deliverable_required');

        // Valid update succeeds.
        $this->patchJson("/api/v1/tasks/{$subtaskId}", [
            'brief' => '**Slice:** Updated second slice.',
            'deliverables' => commandDeliverables(),
        ])->assertOk();
    });

    it('enforces command-or-Proof when replacing deliverables of a standalone task in todo', function (): void {
        $id = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Standalone task',
            'brief' => validBoldBrief(),
            'status' => 'todo',
            'deliverables' => commandDeliverables(),
        ])->assertCreated()->json('data.id');

        $this->patchJson("/api/v1/tasks/{$id}", [
            'deliverables' => reviewOnlyDeliverables(),
        ])->assertStatus(422)->assertJsonPath('error.code', 'tasks.command_deliverable_required');
    });

    it('accepts more than 5 deliverables on create and update (no cap)', function (): void {
        $eight = array_map(static fn (int $n): array => [
            'id' => 'check-'.$n,
            'type' => 'command',
            'description' => 'Check '.$n.' passes.',
            'command' => 'echo ok-'.$n,
        ], range(1, 8));

        $created = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Many deliverables',
            'brief' => validBoldBrief(),
            'status' => 'todo',
            'deliverables' => $eight,
        ])->assertCreated();

        $id = $created->json('data.id');
        expect($created->json('data.work.deliverables'))->toHaveCount(8);

        $nine = [...$eight, [
            'id' => 'check-9',
            'type' => 'review',
            'description' => 'Final check.',
        ]];
        $this->patchJson("/api/v1/tasks/{$id}", ['deliverables' => $nine])
            ->assertOk()
            ->assertJsonCount(9, 'data.work.deliverables');
    });

    it('keeps tasks that already left backlog before this release running, reviewing, and completing without interruption', function (): void {
        $group = Task::topLevel()->create([
            'project_id' => $this->project->id,
            'title' => 'Pre-release in-flight task',
            'brief' => 'Legacy brief without headings.',
            'status' => TaskGroupStatus::Running,
            'orchestration' => 'external',
            'handoffs_gated' => false,
            'implementer_model' => 'claude-opus-5-5',
            'reviewer_model' => 'claude-opus-5-5',
        ]);
        $subtask = Task::query()->create([
            'parent_id' => $group->id,
            'position' => 1,
            'title' => 'Legacy subtask',
            'brief' => 'Legacy subtask brief without Slice.',
            'deliverables' => reviewOnlyDeliverables(),
            'status' => TaskStatus::Running,
        ]);

        $this->patchJson("/api/v1/tasks/{$subtask->id}", ['status' => 'reviewing'])->assertOk();
        $this->patchJson("/api/v1/tasks/{$group->id}", ['status' => 'reviewing'])->assertOk();
        $this->patchJson("/api/v1/tasks/{$subtask->id}", ['status' => 'completed'])->assertOk();
        $this->patchJson("/api/v1/tasks/{$group->id}", ['status' => 'settling'])->assertOk();
        $this->postJson("/api/v1/tasks/{$group->id}/complete")->assertOk()
            ->assertJsonPath('data.status', 'completed')
            ->assertJsonPath('data.todo_readiness', null);
    });

    it('counts list items inside nested Markdown subsections toward their parent section, while sibling headings close it', function (): void {
        $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Nested subsections',
            'brief' => "## Problem\n- Broken check.\n\n## Expected outcome\n- Check passes.\n\n## Guardrails\n### Decided\n- Keep one rule.\n### Out of scope\n- Redesign.",
            'status' => 'todo',
            'deliverables' => commandDeliverables(),
        ])->assertCreated();

        $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Sibling heading closes empty Problem',
            'brief' => "## Problem\n## Notes\n- Not inside Problem.\n\n## Expected outcome\n- Check passes.\n\n## Guardrails\n- Keep one rule.",
            'status' => 'todo',
            'deliverables' => commandDeliverables(),
        ])->assertStatus(422)
            ->assertJsonPath('error.code', 'tasks.brief_invalid');
    });

    it('ignores completed and cancelled subtasks when checking readiness and moving backlog -> todo', function (TaskStatus $finishedStatus): void {
        $group = Task::topLevel()->create([
            'project_id' => $this->project->id,
            'title' => 'Older group returned to backlog',
            'brief' => validBoldBrief(),
            'status' => TaskGroupStatus::Backlog,
            'orchestration' => 'external',
            'handoffs_gated' => false,
            'implementer_model' => 'claude-opus-5-5',
            'reviewer_model' => 'claude-opus-5-5',
        ]);
        Task::query()->create([
            'parent_id' => $group->id,
            'position' => 1,
            'title' => 'Legacy finished subtask',
            'brief' => "Pre-contract brief without Slice.\n<Owner: old question>",
            'deliverables' => reviewOnlyDeliverables(),
            'status' => $finishedStatus,
        ]);
        Task::query()->create([
            'parent_id' => $group->id,
            'position' => 2,
            'title' => 'Remaining open subtask',
            'brief' => '**Slice:** Finish the remaining slice.',
            'deliverables' => commandDeliverables(),
            'status' => TaskStatus::Todo,
        ]);

        $this->getJson("/api/v1/tasks/{$group->id}")
            ->assertOk()
            ->assertJsonPath('data.todo_readiness.ready', true)
            ->assertJsonPath('data.todo_readiness.issues', []);

        $this->patchJson("/api/v1/tasks/{$group->id}", ['status' => 'todo'])
            ->assertOk()
            ->assertJsonPath('data.status', 'todo')
            ->assertJsonPath('data.todo_readiness', null);
    })->with([
        'completed subtask' => [TaskStatus::Completed],
        'cancelled subtask' => [TaskStatus::Cancelled],
    ]);

    it('still enforces Slice and command-or-Proof on the sole open subtask when another subtask is completed', function (): void {
        $group = Task::topLevel()->create([
            'project_id' => $this->project->id,
            'title' => 'Group with invalid remaining open subtask',
            'brief' => validBoldBrief(),
            'status' => TaskGroupStatus::Backlog,
            'orchestration' => 'external',
            'handoffs_gated' => false,
            'implementer_model' => 'claude-opus-5-5',
            'reviewer_model' => 'claude-opus-5-5',
        ]);
        Task::query()->create([
            'parent_id' => $group->id,
            'position' => 1,
            'title' => 'Legacy completed subtask',
            'brief' => 'No Slice heading here.',
            'deliverables' => reviewOnlyDeliverables(),
            'status' => TaskStatus::Completed,
        ]);
        $open = Task::query()->create([
            'parent_id' => $group->id,
            'position' => 2,
            'title' => 'Invalid open subtask',
            'brief' => 'Missing Slice heading.',
            'deliverables' => reviewOnlyDeliverables(),
            'status' => TaskStatus::Todo,
        ]);

        $show = $this->getJson("/api/v1/tasks/{$group->id}")->assertOk();
        $show->assertJsonPath('data.todo_readiness.ready', false);
        $issues = $show->json('data.todo_readiness.issues');
        $messages = implode("\n", array_column($issues, 'message'));
        expect(array_column($issues, 'code'))->toBe(['tasks.brief_invalid', 'tasks.command_deliverable_required'])
            ->and($messages)->toContain('Invalid open subtask')
            ->and($messages)->not->toContain('Legacy completed subtask');

        $this->patchJson("/api/v1/tasks/{$group->id}", ['status' => 'todo'])
            ->assertStatus(422)
            ->assertJsonPath('error.code', 'tasks.brief_invalid');

        $open->update(['brief' => '**Slice:** Valid slice now.']);

        $this->getJson("/api/v1/tasks/{$group->id}")
            ->assertOk()
            ->assertJsonPath('data.todo_readiness.ready', false)
            ->assertJsonPath('data.todo_readiness.issues.0.code', 'tasks.command_deliverable_required');

        $this->patchJson("/api/v1/tasks/{$group->id}", ['status' => 'todo'])
            ->assertStatus(422)
            ->assertJsonPath('error.code', 'tasks.command_deliverable_required');
    });

    it('refuses moving a backlog group to todo when all subtasks are completed or cancelled', function (): void {
        $group = Task::topLevel()->create([
            'project_id' => $this->project->id,
            'title' => 'All subtasks finished',
            'brief' => validBoldBrief(),
            'status' => TaskGroupStatus::Backlog,
            'orchestration' => 'external',
            'handoffs_gated' => false,
            'implementer_model' => 'claude-opus-5-5',
            'reviewer_model' => 'claude-opus-5-5',
        ]);
        Task::query()->create([
            'parent_id' => $group->id,
            'position' => 1,
            'title' => 'Done subtask',
            'brief' => 'Legacy done brief.',
            'deliverables' => reviewOnlyDeliverables(),
            'status' => TaskStatus::Completed,
        ]);
        Task::query()->create([
            'parent_id' => $group->id,
            'position' => 2,
            'title' => 'Cancelled subtask',
            'brief' => 'Legacy cancelled brief.',
            'deliverables' => reviewOnlyDeliverables(),
            'status' => TaskStatus::Cancelled,
        ]);

        $this->getJson("/api/v1/tasks/{$group->id}")
            ->assertOk()
            ->assertJsonPath('data.todo_readiness.ready', false)
            ->assertJsonPath('data.todo_readiness.issues.0.code', 'tasks.no_open_subtasks');

        $this->patchJson("/api/v1/tasks/{$group->id}", ['status' => 'todo'])
            ->assertStatus(422)
            ->assertJsonPath('error.code', 'tasks.no_open_subtasks');
    });
});
