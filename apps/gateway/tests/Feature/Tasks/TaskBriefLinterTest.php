<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Domain\Tasks\TaskBriefLinter;
use App\Domain\Tasks\TaskExtensionState;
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

function cleanBrief(): string
{
    return <<<'MARKDOWN'
## Problem
- Backlog tasks have no advisory quality hints before moving to todo.

## Expected outcome
- Authors see non-blocking warnings when a brief is overly technical or vague.

## Guardrails
- Decided: warnings never block backlog to todo.
MARKDOWN;
}

/** @return list<array<string, string>> */
function cleanCommandDeliverables(): array
{
    return [[
        'id' => 'gateway-tests',
        'type' => 'command',
        'description' => 'Gateway feature tests pass.',
        'command' => 'vendor/bin/pest tests/Feature/Tasks/TaskBriefLinterTest.php',
        'directory' => 'apps/gateway',
    ]];
}

describe('brief lint warnings in todo_readiness', function (): void {
    it('returns empty warnings for a clean backlog task and null outside backlog', function (): void {
        $created = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Clean backlog task',
            'brief' => cleanBrief(),
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        $created->assertJsonPath('data.todo_readiness.ready', true)
            ->assertJsonPath('data.todo_readiness.issues', [])
            ->assertJsonPath('data.todo_readiness.warnings', []);

        $id = $created->json('data.id');
        $this->patchJson("/api/v1/tasks/{$id}", ['status' => 'todo'])
            ->assertOk()
            ->assertJsonPath('data.todo_readiness', null);
    });

    it('flags heavy code jargon in Problem or Expected outcome while ignoring Technical notes and fenced blocks', function (): void {
        $jargonBrief = <<<'MARKDOWN'
**Problem:**
- `apps/gateway/app/Domain/Tasks/TaskBriefContract.php` calls `TaskBriefContract::fromRows()` on `$group->tasks` and `App\Data\Tasks\TaskTodoReadinessData` fails `->assertJsonPath()` in `apps/gateway/tests/Feature/Tasks/TaskBriefContractTest.php`.

**Expected outcome:**
- Plain English outcome.

**Guardrails:**
- Must hold: non-blocking.
MARKDOWN;

        $flagged = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Jargon heavy brief',
            'brief' => $jargonBrief,
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        expect($flagged->json('data.todo_readiness.ready'))->toBeTrue()
            ->and($flagged->json('data.todo_readiness.issues'))->toBe([])
            ->and(array_column($flagged->json('data.todo_readiness.warnings'), 'code'))
            ->toBe([TaskBriefLinter::CodeJargonHeavy]);

        $cleanWithTechNotesAndFences = <<<'MARKDOWN'
## Problem
- Authors need advisory hints on brief quality.

```php
// apps/gateway/app/Domain/Tasks/TaskBriefContract.php
$readiness = TaskBriefContract::fromRows($group->tasks);
$response->assertJsonPath('data.todo_readiness.warnings', []);
App\Data\Tasks\TaskTodoReadinessData::from($readiness);
```

## Expected outcome
- Backlog responses return non-blocking warnings without blocking transitions.

## Guardrails
- Decided: keep warnings advisory.

## Technical notes
- Update `apps/gateway/app/Data/Tasks/TaskTodoReadinessData.php` and `App\Domain\Tasks\TaskBriefContract::readiness()` on `$group->tasks` with `->assertJsonPath()` checks in `apps/gateway/tests/Feature/Tasks/TaskBriefLinterTest.php`.
MARKDOWN;

        $clean = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Tech notes and fenced code ignored',
            'brief' => $cleanWithTechNotesAndFences,
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        $clean->assertJsonPath('data.todo_readiness.warnings', []);
    });

    it('flags oversized standalone tasks without false positives on Gateway+SDK+CLI or multi-subtask groups', function (): void {
        $longBrief = cleanBrief()."\n\n## Details\n".str_repeat("- Additional standalone scope item with extra requirements to carry.\n", 45);
        $long = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Very long standalone task',
            'brief' => $longBrief,
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        expect(array_column($long->json('data.todo_readiness.warnings'), 'code'))
            ->toContain(TaskBriefLinter::CodeStandaloneOversized);

        $mixedAreas = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Mixed unrelated areas standalone',
            'brief' => cleanBrief()."\n\n## Technical notes\n- Touch apps/gateway, apps/agent, and apps/desktop in one standalone task.",
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        expect(array_column($mixedAreas->json('data.todo_readiness.warnings'), 'code'))
            ->toBe([TaskBriefLinter::CodeStandaloneOversized]);

        $apiStack = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Normal Gateway + SDK + CLI feature',
            'brief' => cleanBrief()."\n\n## Technical notes\n- Update apps/gateway, packages/php-sdk, and apps/cli together.",
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        $apiStack->assertJsonPath('data.todo_readiness.warnings', []);

        $multiSubtask = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Multi-subtask group with long brief',
            'brief' => $longBrief,
            'status' => 'backlog',
            'subtasks' => [
                ['title' => 'First slice', 'brief' => '**Slice:** First part.', 'deliverables' => cleanCommandDeliverables()],
                ['title' => 'Second slice', 'brief' => '**Slice:** Second part.', 'deliverables' => cleanCommandDeliverables()],
            ],
        ])->assertCreated();

        expect(array_column($multiSubtask->json('data.todo_readiness.warnings'), 'code'))
            ->not->toContain(TaskBriefLinter::CodeStandaloneOversized);
    });

    it('flags weak grep/test-only commands and multi-path pest --parallel with labels, while allowing paired runners', function (): void {
        $weak = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Weak standalone commands',
            'brief' => cleanBrief(),
            'status' => 'backlog',
            'deliverables' => [
                [
                    'id' => 'grep-only',
                    'type' => 'command',
                    'description' => 'Check string exists.',
                    'command' => 'grep -q warnings docs/reference/tasks.md',
                    'directory' => '.',
                ],
                [
                    'id' => 'multi-parallel',
                    'type' => 'command',
                    'description' => 'Run two test files in parallel.',
                    'command' => 'vendor/bin/pest --parallel tests/Feature/Tasks/A.php tests/Feature/Tasks/B.php',
                    'directory' => 'apps/gateway',
                ],
                [
                    'id' => 'paired-grep',
                    'type' => 'command',
                    'description' => 'Grep paired with pest.',
                    'command' => 'grep -q warnings docs/reference/tasks.md && cd apps/gateway && vendor/bin/pest tests/Feature/Tasks/TaskBriefLinterTest.php',
                    'directory' => '.',
                ],
                [
                    'id' => 'single-parallel',
                    'type' => 'command',
                    'description' => 'Single path with pest --parallel.',
                    'command' => 'vendor/bin/pest --parallel tests/Feature/Tasks',
                    'directory' => 'apps/gateway',
                ],
            ],
        ])->assertCreated();

        $warnings = $weak->json('data.todo_readiness.warnings');
        expect($warnings)->toHaveCount(2)
            ->and(array_column($warnings, 'code'))->toBe([
                TaskBriefLinter::CodeWeakCommandDeliverable,
                TaskBriefLinter::CodeWeakCommandDeliverable,
            ])
            ->and($warnings[0]['message'])->toContain('grep-only')
            ->and($warnings[1]['message'])->toContain('multi-parallel');

        $subtaskWeak = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Subtask weak command',
            'brief' => cleanBrief(),
            'status' => 'backlog',
            'subtasks' => [
                [
                    'title' => 'Doc check',
                    'brief' => '**Slice:** Verify doc file exists.',
                    'deliverables' => [[
                        'id' => 'file-exists',
                        'type' => 'command',
                        'description' => 'Check file exists.',
                        'command' => 'test -f docs/reference/tasks.md',
                        'directory' => '.',
                    ]],
                ],
                [
                    'title' => 'Unit tests',
                    'brief' => '**Slice:** Run tests.',
                    'deliverables' => cleanCommandDeliverables(),
                ],
            ],
        ])->assertCreated();

        $subtaskWarnings = $subtaskWeak->json('data.todo_readiness.warnings');
        expect($subtaskWarnings)->toHaveCount(1)
            ->and($subtaskWarnings[0]['code'])->toBe(TaskBriefLinter::CodeWeakCommandDeliverable)
            ->and($subtaskWarnings[0]['message'])->toContain('Doc check')->toContain('file-exists');
    });

    it('flags open-ended outcome hedges in Expected outcome only', function (): void {
        $hedgedBrief = <<<'MARKDOWN'
**Problem:**
- Users cannot preview lint warnings.

**Expected outcome:**
- Show warnings in CLI, SDK, etc. and figure out the rest later.

**Guardrails:**
- Decided: keep warnings advisory.
MARKDOWN;

        $flagged = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Vague outcome brief',
            'brief' => $hedgedBrief,
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        expect($flagged->json('data.todo_readiness.ready'))->toBeTrue()
            ->and(array_column($flagged->json('data.todo_readiness.warnings'), 'code'))
            ->toBe([TaskBriefLinter::CodeVagueOutcome]);

        // Moving a warning-bearing task to todo still succeeds.
        $id = $flagged->json('data.id');
        $this->patchJson("/api/v1/tasks/{$id}", ['status' => 'todo'])
            ->assertOk()
            ->assertJsonPath('data.status', 'todo')
            ->assertJsonPath('data.todo_readiness', null);

        // Hedges inside Technical notes are ignored.
        $clean = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Hedge in tech notes only',
            'brief' => cleanBrief()."\n\n## Technical notes\n- Exact threshold is TBD; tune etc. later.",
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        $clean->assertJsonPath('data.todo_readiness.warnings', []);
    });

    it('reports coexisting hard issues and advisory warnings, including in compact backlog list responses', function (): void {
        $created = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Issues and warnings together',
            'brief' => "## Expected outcome\n- Handle notifications, badges, and so on.\n",
            'status' => 'backlog',
            'deliverables' => [[
                'id' => 'grep-check',
                'type' => 'command',
                'description' => 'Grep only.',
                'command' => 'grep -q foo README.md',
                'directory' => '.',
            ]],
        ])->assertCreated();

        expect($created->json('data.todo_readiness.ready'))->toBeFalse()
            ->and(array_column($created->json('data.todo_readiness.issues'), 'code'))->toContain('tasks.brief_invalid')
            ->and(array_column($created->json('data.todo_readiness.warnings'), 'code'))->toBe([
                TaskBriefLinter::CodeWeakCommandDeliverable,
                TaskBriefLinter::CodeVagueOutcome,
            ]);

        $list = $this->getJson('/api/v1/tasks?status=backlog&compact=true')
            ->assertOk();

        $row = collect($list->json('data'))->firstWhere('id', $created->json('data.id'));
        expect($row)->not->toBeNull()
            ->and($row['todo_readiness']['ready'])->toBeFalse()
            ->and(array_column($row['todo_readiness']['warnings'], 'code'))->toBe([
                TaskBriefLinter::CodeWeakCommandDeliverable,
                TaskBriefLinter::CodeVagueOutcome,
            ]);
    });

    it('classifies invoked shell commands accurately for weak-command detection', function (): void {
        $weakCommands = [
            'grep-pest' => 'grep -q pest composer.json',
            'test-pest' => 'test -x vendor/bin/pest',
            'test-swamp' => 'test -f swamp/workflows/build.yaml',
            'bracket-single' => '[ -f README.md ]',
            'bracket-double' => '[[ -f README.md ]]',
            'abs-grep' => '/usr/bin/grep -q warnings docs/reference/tasks.md',
            'env-grep' => 'LC_ALL=C grep -q warnings docs/reference/tasks.md',
        ];

        $deliverables = [];
        foreach ($weakCommands as $id => $cmd) {
            $deliverables[] = [
                'id' => $id,
                'type' => 'command',
                'description' => "Check {$id}.",
                'command' => $cmd,
                'directory' => '.',
            ];
        }

        $flagged = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Weak command edge cases',
            'brief' => cleanBrief(),
            'status' => 'backlog',
            'deliverables' => $deliverables,
        ])->assertCreated();

        $warnings = $flagged->json('data.todo_readiness.warnings');
        expect($warnings)->toHaveCount(count($weakCommands));
        foreach (array_keys($weakCommands) as $idx => $id) {
            expect($warnings[$idx]['code'])->toBe(TaskBriefLinter::CodeWeakCommandDeliverable)
                ->and($warnings[$idx]['message'])->toContain($id);
        }

        $pairedRunners = [
            'check-crates' => 'grep -q foo Cargo.toml && scripts/check-crates test --locked',
            'go-test' => 'test -f go.mod && go test ./...',
            'pytest' => 'grep -q def app.py && pytest',
            'node-test' => 'grep -q export index.js && node --test',
        ];
        $pairedDeliverables = [];
        foreach ($pairedRunners as $id => $cmd) {
            $pairedDeliverables[] = [
                'id' => $id,
                'type' => 'command',
                'description' => "Paired {$id}.",
                'command' => $cmd,
                'directory' => '.',
            ];
        }

        $clean = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Paired real test runners',
            'brief' => cleanBrief(),
            'status' => 'backlog',
            'deliverables' => $pairedDeliverables,
        ])->assertCreated();

        $clean->assertJsonPath('data.todo_readiness.warnings', []);
    });

    it('counts only positional paths in pest --parallel invocations', function (): void {
        $safeCommands = [
            'filter-spaces' => "vendor/bin/pest --parallel --filter 'flags weak grep' tests/Feature/Tasks/TaskBriefLinterTest.php",
            'log-junit' => 'vendor/bin/pest --parallel --log-junit report.xml tests/Feature/Tasks/TaskBriefLinterTest.php',
            'pipe-tee' => 'vendor/bin/pest --parallel tests/Feature/Tasks/TaskBriefLinterTest.php | tee test.log',
            'redirect-out' => 'vendor/bin/pest --parallel tests/Feature/Tasks/TaskBriefLinterTest.php > test.log 2>&1',
            'newline-next' => "vendor/bin/pest --parallel tests/Feature/Tasks/TaskBriefLinterTest.php\necho done",
        ];

        $deliverables = [];
        foreach ($safeCommands as $id => $cmd) {
            $deliverables[] = [
                'id' => $id,
                'type' => 'command',
                'description' => "Safe {$id}.",
                'command' => $cmd,
                'directory' => 'apps/gateway',
            ];
        }

        $clean = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Single-path pest parallel with flags, pipes, redirections, newlines',
            'brief' => cleanBrief(),
            'status' => 'backlog',
            'deliverables' => $deliverables,
        ])->assertCreated();

        $clean->assertJsonPath('data.todo_readiness.warnings', []);

        $quoted = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Quoted pest binary with two paths',
            'brief' => cleanBrief(),
            'status' => 'backlog',
            'deliverables' => [[
                'id' => 'quoted-pest',
                'type' => 'command',
                'description' => 'Quoted pest with two paths.',
                'command' => '"vendor/bin/pest" --parallel tests/Feature/Tasks/A.php tests/Feature/Tasks/B.php',
                'directory' => 'apps/gateway',
            ]],
        ])->assertCreated();

        expect(array_column($quoted->json('data.todo_readiness.warnings'), 'code'))
            ->toBe([TaskBriefLinter::CodeWeakCommandDeliverable]);
    });

    it('preserves fence and section boundaries across blockquotes, list markers, and bold sub-labels', function (): void {
        $blockquoteAndTechNotes = <<<'MARKDOWN'
## Problem
- Authors need clean lint boundaries.

> ```php
> // apps/gateway/app/Domain/Tasks/TaskBriefContract.php
> $x = TaskBriefContract::fromRows($group->tasks);
> $res->assertJsonPath('data.todo_readiness.warnings', []);
> App\Data\Tasks\TaskTodoReadinessData::from($x);
> // TBD etc.
> ```

## Expected outcome
- Concrete resolvers are returned cleanly.

## Guardrails
- Decided: keep warnings advisory.

## Technical notes
**Example:**
- Sample output format.

### Expected outcome
- Placeholder text is TBD here inside Technical notes.
MARKDOWN;

        $clean = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Blockquote fence and nested Technical notes heading',
            'brief' => $blockquoteAndTechNotes,
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        $clean->assertJsonPath('data.todo_readiness.warnings', []);

        $listFenceThenHedge = <<<'MARKDOWN'
## Problem
- List item contains a fenced example:
- ```php
  $x = TaskBriefContract::fromRows($group->tasks);
  $res->assertJsonPath('a', 'b');
  App\Data\Tasks\TaskTodoReadinessData::from($x);
  apps/gateway/app/Domain/Tasks/TaskBriefLinter.php
  ```

## Expected outcome
- Handle notifications and figure out the rest later.

## Guardrails
- Decided: keep warnings advisory.
MARKDOWN;

        $hedged = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'List fence closes properly before Expected outcome hedge',
            'brief' => $listFenceThenHedge,
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        expect(array_column($hedged->json('data.todo_readiness.warnings'), 'code'))
            ->toBe([TaskBriefLinter::CodeVagueOutcome]);
    });

    it('ignores Out of scope mentions and inspects deliverable directory and paths for standalone_oversized', function (): void {
        $outOfScope = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Gateway + SDK + CLI with out-of-scope agent/desktop',
            'brief' => cleanBrief()."\n- Out of scope: changes to apps/agent or apps/desktop.\n\n## Technical notes\n- Update apps/gateway, packages/php-sdk, and apps/cli.",
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        $outOfScope->assertJsonPath('data.todo_readiness.warnings', []);

        $viaDirectories = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Three areas via deliverable directory',
            'brief' => cleanBrief(),
            'status' => 'backlog',
            'deliverables' => [
                [
                    'id' => 'gw',
                    'type' => 'command',
                    'description' => 'Gateway tests.',
                    'command' => 'vendor/bin/pest tests/Feature/Tasks/TaskBriefLinterTest.php',
                    'directory' => 'apps/gateway',
                ],
                [
                    'id' => 'agent',
                    'type' => 'command',
                    'description' => 'Agent tests.',
                    'command' => 'scripts/check-crates test --locked',
                    'directory' => 'apps/agent',
                ],
                [
                    'id' => 'desktop',
                    'type' => 'command',
                    'description' => 'Desktop check.',
                    'command' => 'cargo clippy',
                    'directory' => 'apps/desktop',
                ],
            ],
        ])->assertCreated();

        expect(array_column($viaDirectories->json('data.todo_readiness.warnings'), 'code'))
            ->toBe([TaskBriefLinter::CodeStandaloneOversized]);

        $viaPaths = TaskBriefLinter::lint(cleanBrief(), [[
            'id' => 'multi-area',
            'type' => 'command',
            'description' => 'Run tests.',
            'command' => 'vendor/bin/pest tests/Feature/Tasks/TaskBriefLinterTest.php',
            'directory' => 'apps/gateway',
            'paths' => ['apps/agent/src/lib.rs', 'apps/desktop/src/main.rs'],
        ]], []);

        expect(array_map(static fn ($w): string => $w->code, $viaPaths))
            ->toBe([TaskBriefLinter::CodeStandaloneOversized]);
    });

    it('allows literal filesystem paths like /etc/resolv.conf without triggering brief.vague_outcome', function (): void {
        $brief = <<<'MARKDOWN'
## Problem
- DNS resolver configuration is not read from the host.

## Expected outcome
- Read the configured resolvers from `/etc/resolv.conf`.

## Guardrails
- Decided: keep warnings advisory.
MARKDOWN;

        $clean = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Read /etc/resolv.conf',
            'brief' => $brief,
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        $clean->assertJsonPath('data.todo_readiness.warnings', []);
    });

    it('detects dense inline method calls, response fields, and DTO class names as jargon_heavy', function (): void {
        $jsMethodsBrief = <<<'MARKDOWN'
## Problem
- Task list updates are inconsistent.

## Expected outcome
- Call `fetchTasks()`, `parseResponse()`, `normalizeRows()`, `renderList()`, `updateState()`, and `dispatchEvent()` on refresh.

## Guardrails
- Decided: keep warnings advisory.
MARKDOWN;

        $jsFlagged = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Six backticked JS method calls',
            'brief' => $jsMethodsBrief,
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        expect(array_column($jsFlagged->json('data.todo_readiness.warnings'), 'code'))
            ->toBe([TaskBriefLinter::CodeJargonHeavy]);

        $fieldsAndDtosBrief = <<<'MARKDOWN'
## Problem
- Task readiness payload is incomplete.

## Expected outcome
- Populate `todo_readiness`, `taskable_id`, `pr_mode_source`, `last_activity_at`, `deployed_at`, and `pr_opened_at` on `TaskTodoReadinessData` and `TaskGroupResponse`.

## Guardrails
- Decided: keep warnings advisory.
MARKDOWN;

        $dtoFlagged = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Six backticked response fields and two DTO class names',
            'brief' => $fieldsAndDtosBrief,
            'status' => 'backlog',
            'deliverables' => cleanCommandDeliverables(),
        ])->assertCreated();

        expect(array_column($dtoFlagged->json('data.todo_readiness.warnings'), 'code'))
            ->toBe([TaskBriefLinter::CodeJargonHeavy]);
    });

    it('honors shell comments and runner wrappers in weak-command and pest --parallel checks', function (): void {
        $commentedRunner = TaskBriefLinter::lint(cleanBrief(), [[
            'id' => 'commented-pest',
            'type' => 'command',
            'description' => 'Test file exists with commented runner.',
            'command' => 'test -f README.md # verify output && vendor/bin/pest',
            'directory' => '.',
        ]], []);

        expect(array_map(static fn ($w): string => $w->code, $commentedRunner))
            ->toBe([TaskBriefLinter::CodeWeakCommandDeliverable]);

        $wrappedRunners = TaskBriefLinter::lint(cleanBrief(), [
            [
                'id' => 'pest-plain',
                'type' => 'command',
                'description' => 'Paired with pest-plain.',
                'command' => 'test -f README.md && ../../bin/pest-plain vendor/bin/pest tests/Feature/Tasks/TaskBriefLinterTest.php',
                'directory' => 'apps/gateway',
            ],
            [
                'id' => 'npx-vitest',
                'type' => 'command',
                'description' => 'Paired with npx vitest.',
                'command' => 'grep -q vitest package.json && npx vitest run',
                'directory' => 'apps/web',
            ],
            [
                'id' => 'bunx-playwright',
                'type' => 'command',
                'description' => 'Paired with bunx playwright.',
                'command' => 'grep -q playwright package.json && bunx playwright test',
                'directory' => 'apps/web',
            ],
        ], []);

        expect($wrappedRunners)->toBe([]);

        $safeParallel = TaskBriefLinter::lint(cleanBrief(), [
            [
                'id' => 'trailing-comment',
                'type' => 'command',
                'description' => 'Single path with trailing shell comment.',
                'command' => 'vendor/bin/pest --parallel tests/Feature/Tasks/TaskBriefLinterTest.php # focused suite',
                'directory' => 'apps/gateway',
            ],
            [
                'id' => 'value-flags',
                'type' => 'command',
                'description' => 'Single path with exclude-filter, exclude-testsuite, runner.',
                'command' => 'vendor/bin/pest --parallel --exclude-filter slow --exclude-testsuite Unit --runner WrapperRunner tests/Feature/Tasks/TaskBriefLinterTest.php',
                'directory' => 'apps/gateway',
            ],
        ], []);

        expect($safeParallel)->toBe([]);

        $flaggedParallel = TaskBriefLinter::lint(cleanBrief(), [
            [
                'id' => 'pest-plain-multi',
                'type' => 'command',
                'description' => 'Two paths through pest-plain.',
                'command' => '../../bin/pest-plain vendor/bin/pest --parallel A.php B.php',
                'directory' => 'apps/gateway',
            ],
            [
                'id' => 'testdox-summary-multi',
                'type' => 'command',
                'description' => 'Boolean --testdox-summary with two paths.',
                'command' => 'vendor/bin/pest --parallel --testdox-summary A.php B.php',
                'directory' => 'apps/gateway',
            ],
        ], []);

        expect(array_map(static fn ($w): string => $w->code, $flaggedParallel))->toBe([
            TaskBriefLinter::CodeWeakCommandDeliverable,
            TaskBriefLinter::CodeWeakCommandDeliverable,
        ]);
    });

    it('preserves nested container fences and prevents quoted fences from closing unquoted outer fences', function (): void {
        $brief = <<<'MARKDOWN'
## Problem
- > ```php
  > $x = TaskBriefContract::fromRows($group->tasks);
  > $res->assertJsonPath('a', 'b');
  > App\Data\Tasks\TaskTodoReadinessData::from($x);
  > apps/gateway/app/Domain/Tasks/TaskBriefLinter.php
  > ```
1) ```php
   $y = TaskBriefContract::fromRows($group->tasks);
   $res->assertJsonPath('c', 'd');
   App\Data\Tasks\TaskTodoReadinessData::from($y);
   apps/gateway/app/Domain/Tasks/TaskBriefContract.php
   ```

```markdown
> ```
Inside outer unquoted markdown fence: TBD etc. and `fetchTasks()`, `parseResponse()`, `renderList()`, `updateState()`.
```

## Expected outcome
- Plain English outcome with no hedges.

## Guardrails
- Decided: keep warnings advisory.
MARKDOWN;

        expect(TaskBriefLinter::lint($brief, cleanCommandDeliverables(), []))->toBe([]);
    });

    it('excludes indented child bullets under Out of scope while keeping preceding in-scope text on the same line', function (): void {
        $childBulletsOutOfScope = <<<'MARKDOWN'
## Problem
- Update apps/gateway, packages/php-sdk, and apps/cli.

## Expected outcome
- Consistent readiness warnings.

## Guardrails
- Out of scope:
  - apps/agent
  - apps/desktop
MARKDOWN;

        expect(TaskBriefLinter::lint($childBulletsOutOfScope, cleanCommandDeliverables(), []))->toBe([]);

        $inlineInScopeBeforeOutOfScope = <<<'MARKDOWN'
## Problem
- Update apps/gateway, apps/agent, and apps/desktop; Out of scope: swamp/ workflows.

## Expected outcome
- Consistent behavior across the three apps.

## Guardrails
- Decided: keep warnings advisory.
MARKDOWN;

        expect(array_map(
            static fn ($w): string => $w->code,
            TaskBriefLinter::lint($inlineInScopeBeforeOutOfScope, cleanCommandDeliverables(), []),
        ))->toBe([TaskBriefLinter::CodeStandaloneOversized]);
    });

    it('skips completed and cancelled subtasks when computing readiness warnings', function (): void {
        $created = $this->postJson('/api/v1/tasks', [
            'project_id' => $this->project->id,
            'title' => 'Group with finished subtask',
            'brief' => cleanBrief(),
            'status' => 'backlog',
            'subtasks' => [
                [
                    'title' => 'Open clean slice',
                    'brief' => '**Slice:** Open slice.',
                    'deliverables' => cleanCommandDeliverables(),
                ],
                [
                    'title' => 'Finished weak slice',
                    'brief' => '**Slice:** Finished slice.',
                    'deliverables' => [[
                        'id' => 'weak-finished',
                        'type' => 'command',
                        'description' => 'Check file exists.',
                        'command' => 'test -f README.md',
                        'directory' => '.',
                    ]],
                ],
            ],
        ])->assertCreated();

        $groupId = $created->json('data.id');
        $finishedSubtaskId = $created->json('data.subtasks.1.id');

        Task::query()->whereKey($finishedSubtaskId)->update(['status' => TaskStatus::Completed]);
        $this->getJson("/api/v1/tasks/{$groupId}")
            ->assertOk()
            ->assertJsonPath('data.todo_readiness.warnings', []);

        Task::query()->whereKey($finishedSubtaskId)->update(['status' => TaskStatus::Cancelled]);
        $this->getJson("/api/v1/tasks/{$groupId}")
            ->assertOk()
            ->assertJsonPath('data.todo_readiness.warnings', []);
    });

    it('unwraps launcher options and ParaTest/PHPUnit value-taking flags cleanly', function (): void {
        $launcherCommands = [
            'npm-exec-playwright' => 'test -f README.md && npm exec -- playwright test launch.spec.cjs --workers=1',
            'npm-exec-vitest' => 'test -f README.md && npm exec -- vitest run',
            'npx-package-tsc' => 'test -f README.md && npx --package typescript tsc --noEmit',
            'bun-x-bun-vitest' => 'test -f README.md && bun x --bun vitest run',
        ];
        $deliverables = [];
        foreach ($launcherCommands as $id => $cmd) {
            $deliverables[] = [
                'id' => $id,
                'type' => 'command',
                'description' => "Launcher {$id}.",
                'command' => $cmd,
                'directory' => '.',
            ];
        }

        expect(TaskBriefLinter::lint(cleanBrief(), $deliverables, []))->toBe([]);

        $paratestFlags = TaskBriefLinter::lint(cleanBrief(), [[
            'id' => 'paratest-value-flags',
            'type' => 'command',
            'description' => 'Single path with ParaTest/PHPUnit value-taking flags.',
            'command' => 'vendor/bin/pest --parallel --max-processes 4 --shard-test-distribution random --shard-test-distribution-seed 42 --default-time-limit 10 --retry 2 --coverage-openclover cov.xml tests/Feature/Tasks/TaskBriefLinterTest.php',
            'directory' => 'apps/gateway',
        ]], []);

        expect($paratestFlags)->toBe([]);
    });

    it('does not let list-prefixed fence text prematurely close an active fenced code block', function (): void {
        $brief = <<<'MARKDOWN'
## Problem
```markdown
- ```
* ```
+ ```
1. ```
1) ```
Still inside the outer fence: TBD etc. and `fetchTasks()`, `parseResponse()`, `renderList()`, `updateState()`.
```

## Expected outcome
- Plain English outcome with no hedges.

## Guardrails
- Decided: keep warnings advisory.
MARKDOWN;

        expect(TaskBriefLinter::lint($brief, cleanCommandDeliverables(), []))->toBe([]);
    });

    it('expands npm exec and npx -c / --call shell strings for weak-command and pest --parallel checks', function (): void {
        $pairedRunners = TaskBriefLinter::lint(cleanBrief(), [
            [
                'id' => 'npm-exec-c-playwright',
                'type' => 'command',
                'description' => 'Paired with npm exec -c playwright.',
                'command' => "test -f package.json && npm exec -c 'playwright test launch.spec.cjs --workers=1'",
                'directory' => 'apps/web',
            ],
            [
                'id' => 'npx-call-eq-vitest',
                'type' => 'command',
                'description' => 'Paired with npx --call=vitest.',
                'command' => "test -f package.json && npx --call='vitest run'",
                'directory' => 'apps/web',
            ],
        ], []);

        expect($pairedRunners)->toBe([]);

        $weakInner = TaskBriefLinter::lint(cleanBrief(), [
            [
                'id' => 'npm-exec-c-test',
                'type' => 'command',
                'description' => 'Weak test inside npm exec -c.',
                'command' => "npm exec -c 'test -f package.json'",
                'directory' => 'apps/web',
            ],
            [
                'id' => 'npx-call-eq-grep',
                'type' => 'command',
                'description' => 'Weak grep inside npx --call=.',
                'command' => "npx --call='grep -q warnings README.md'",
                'directory' => '.',
            ],
            [
                'id' => 'npm-exec-call-pest-multi',
                'type' => 'command',
                'description' => 'Multi-path pest --parallel inside npm exec --call.',
                'command' => "npm exec --call 'vendor/bin/pest --parallel tests/A.php tests/B.php'",
                'directory' => 'apps/gateway',
            ],
        ], []);

        expect(array_map(static fn ($w): string => $w->code, $weakInner))->toBe([
            TaskBriefLinter::CodeWeakCommandDeliverable,
            TaskBriefLinter::CodeWeakCommandDeliverable,
            TaskBriefLinter::CodeWeakCommandDeliverable,
        ]);
    });
});
