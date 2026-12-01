<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Domain\Tasks\TaskBriefContract;
use App\Domain\Tasks\TaskExtensionState;
use App\Models\Node;
use App\Models\Project;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

use function Pest\Laravel\postJson;
use function Pest\Laravel\withServerVariables;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    config(['app.url' => 'https://gateway.orbit']);
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway-node',
        'status' => 'active',
        'platform' => 'linux',
        'wireguard_ip' => '10.44.0.2',
        'public_ssh_host' => '10.44.0.2',
        'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip]);
    app(TaskExtensionState::class)->enable();
    $this->project = Project::query()->create([
        'name' => 'orbit',
        'slug' => 'orbit',
        'repository_url' => 'https://github.com/hardimpactdev/orbit.git',
        'default_branch' => 'main',
        'root' => 'public',
    ]);
});

/**
 * @param  array<string, mixed>  $params
 * @return array<string, mixed>
 */
function mcpCall(string $method, array $params = [], int $id = 1): array
{
    return postJson('https://gateway.orbit/mcp', [
        'jsonrpc' => '2.0',
        'id' => $id,
        'method' => $method,
        'params' => $params === [] ? (object) [] : $params,
    ])->assertOk()->json();
}

describe('MCP task brief contract', function (): void {
    it('surfaces the universal task contract in OrbitServer initialize instructions and tool schemas', function (): void {
        $init = mcpCall('initialize', [
            'protocolVersion' => '2025-11-25',
            'capabilities' => (object) [],
            'clientInfo' => ['name' => 'test', 'version' => '1'],
        ]);

        $instructions = $init['result']['instructions'] ?? '';
        expect($instructions)->toContain('**Problem:**')
            ->toContain('**Expected outcome:**')
            ->toContain('**Guardrails:**')
            ->toContain('**Proof:**')
            ->toContain('todo_readiness')
            ->toContain('standalone');

        $tools = collect(mcpCall('tools/list')['result']['tools'] ?? [])->keyBy('name');
        $create = $tools->get('task-create');
        $update = $tools->get('task-update');

        expect($create)->toBeArray()
            ->and($create['description'])->toContain('**Problem:**')
            ->toContain('**Expected outcome:**')
            ->toContain('**Guardrails:**')
            ->toContain('**Slice:**')
            ->toContain('**Proof:**')
            ->toContain('todo_readiness')
            ->and($create['inputSchema']['properties']['deliverables'] ?? [])->not->toHaveKey('maxItems')
            ->and($update)->toBeArray()
            ->and($update['description'])->toContain('**Problem:**')
            ->toContain('**Guardrails:**')
            ->toContain('todo_readiness')
            ->and($update['inputSchema']['properties']['deliverables'] ?? [])->not->toHaveKey('maxItems');
    });

    it('returns inline todo_readiness on MCP task-create in backlog and structured 422 refusal on MCP task-create in todo', function (): void {
        $backlog = mcpCall('tools/call', [
            'name' => 'task-create',
            'arguments' => [
                'project_id' => $this->project->id,
                'title' => 'Capture idea',
                'brief' => 'Raw capture in backlog.',
            ],
        ]);

        expect($backlog['result']['isError'] ?? false)->toBeFalse();
        $backlogBody = json_decode((string) ($backlog['result']['content'][0]['text'] ?? ''), true, flags: JSON_THROW_ON_ERROR);
        expect($backlogBody['data']['status'])->toBe('backlog')
            ->and($backlogBody['data']['todo_readiness']['ready'])->toBeFalse()
            ->and(array_column($backlogBody['data']['todo_readiness']['issues'], 'code'))
            ->toContain('tasks.no_subtasks')
            ->toContain('tasks.brief_invalid');

        $refusedBrief = mcpCall('tools/call', [
            'name' => 'task-create',
            'arguments' => [
                'project_id' => $this->project->id,
                'title' => 'Bad todo brief',
                'brief' => 'Not structured.',
                'status' => 'todo',
                'deliverables' => [[
                    'id' => 'tests',
                    'type' => 'command',
                    'description' => 'Run tests.',
                    'command' => 'vendor/bin/pest',
                ]],
            ],
        ], id: 2);

        expect($refusedBrief['result']['isError'] ?? false)->toBeTrue();
        $refusedBody = json_decode((string) ($refusedBrief['result']['content'][0]['text'] ?? ''), true, flags: JSON_THROW_ON_ERROR);
        expect($refusedBody['status'])->toBe(422)
            ->and($refusedBody['error']['code'])->toBe('tasks.brief_invalid')
            ->and($refusedBody['error']['details']['issues'])->toBeArray()->not->toBeEmpty()
            ->and($refusedBody['error']['details']['required_template'])->toBe(TaskBriefContract::RequiredTemplate);

        $refusedCommand = mcpCall('tools/call', [
            'name' => 'task-create',
            'arguments' => [
                'project_id' => $this->project->id,
                'title' => 'Review only without proof',
                'brief' => "**Problem:**\n- Missing check.\n\n**Expected outcome:**\n- Check exists.\n\n**Guardrails:**\n- Keep scope narrow.",
                'status' => 'todo',
                'deliverables' => [[
                    'id' => 'verdict',
                    'type' => 'review',
                    'description' => 'Reviewer confirms.',
                ]],
            ],
        ], id: 3);

        expect($refusedCommand['result']['isError'] ?? false)->toBeTrue();
        $refusedCommandBody = json_decode((string) ($refusedCommand['result']['content'][0]['text'] ?? ''), true, flags: JSON_THROW_ON_ERROR);
        expect($refusedCommandBody['status'])->toBe(422)
            ->and($refusedCommandBody['error']['code'])->toBe('tasks.command_deliverable_required')
            ->and($refusedCommandBody['error']['details']['required_template'])->toBe(TaskBriefContract::RequiredTemplate);
    });
});
