<?php

declare(strict_types=1);

use App\Actions\Tasks\StartTaskProvisionAction;
use App\Actions\Tasks\StartTaskTurnAction;
use App\Data\Tasks\TaskTurnData;
use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationKinds;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\AssistanceKind;
use App\Domain\Tasks\TaskAssistance;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskMode;
use App\Domain\Tasks\TaskNodeCapacity;
use App\Domain\Tasks\TaskProvisionIntent;
use App\Domain\Tasks\TaskResume;
use App\Domain\Tasks\TaskStart;
use App\Domain\Tasks\TaskStatus;
use App\Jobs\Tasks\RetryTaskCopyCreate;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\ProofWarmCopy;
use App\Models\Task;
use App\Models\TaskDriveClaim;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Tests\Support\MigratedDatabaseCopy;
use Tests\Support\TimeBudget;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    $this->gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway',
        'status' => 'active',
        'platform' => 'linux',
        'public_ssh_host' => '10.44.0.2',
        'wireguard_ip' => '10.44.0.2',
        'instance_bridge' => 'orbitbr0',
        'user' => 'orbit',
    ]));
    $this->gateway->forceFill(['instance_bridge' => '10.200.0.0/24'])->save();
    $this->gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.2']);
    app(TaskExtensionState::class)->enable();

    $this->project = Project::query()->create([
        'name' => 'app',
        'slug' => 'app',
        'repository_url' => 'https://github.com/example/app.git',
        'default_branch' => 'main',
        'root' => 'public',
    ]);

    $this->defaultInstance = Instance::query()->create([
        'project_id' => $this->project->id,
        'node_id' => $this->gateway->id,
        'name' => DefaultInstanceName::Name,
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/workspace',
        'branch' => 'main',
        'checkout_path' => '/srv/workspace',
    ]);
    InstanceRuntime::query()->create([
        'instance_id' => $this->defaultInstance->id,
        'node_id' => $this->gateway->id,
        'incus_project' => 'default',
        'container_name' => 'app-default',
        'bridge_address' => '10.200.0.10',
        'power_state' => InstanceRuntimePowerState::Running,
        'runtime_version' => 'v1',
        'agent_version' => 'v1',
        'seed_commit' => str_repeat('a', 40),
        'seed_taken_at' => now(),
    ]);
});

function driveBrief(): string
{
    return "**Problem:**\n- Task needs admission.\n\n**Expected outcome:**\n- Task runs cleanly.\n\n**Guardrails:**\n- Stay within Node capacity.\n\n**Proof:**\n- Pest suite passes.";
}

function createTaskViaApi($test, int $projectId, array $overrides = []): array
{
    $payload = array_merge([
        'project_id' => $projectId,
        'title' => 'Test task',
        'brief' => driveBrief(),
        'status' => 'todo',
        'deliverables' => [
            ['id' => 'check', 'type' => 'review', 'description' => 'Reviewed'],
        ],
    ], $overrides);

    return $test->postJson('/api/v1/tasks', $payload)
        ->assertCreated()
        ->json('data');
}

it('defaults new tasks to automatic mode and allows switching mode anytime without locking agent settings', function (): void {
    $created = createTaskViaApi($this, $this->project->id);
    expect($created['mode'])->toBe('automatic');

    $manual = createTaskViaApi($this, $this->project->id, ['mode' => 'manual']);
    expect($manual['mode'])->toBe('manual');

    // Move to running and switch mode mid-task; agent settings remain switchable until a role has a thread.
    $group = Task::topLevel()->findOrFail($created['id']);
    $group->update(['status' => TaskGroupStatus::Running]);

    $this->patchJson("/api/v1/tasks/{$group->id}", ['mode' => 'manual'])
        ->assertOk()
        ->assertJsonPath('data.mode', 'manual');

    $this->patchJson("/api/v1/tasks/{$group->id}", ['mode' => 'automatic'])
        ->assertOk()
        ->assertJsonPath('data.mode', 'automatic');
});

it('uses 12 as the default limit for beast and 1 for other nodes', function (): void {
    $beast = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'beast',
        'status' => 'active',
        'platform' => 'linux',
        'public_ssh_host' => '10.44.0.9',
        'wireguard_ip' => '10.44.0.9',
        'user' => 'orbit',
    ]));

    expect(TaskNodeCapacity::limit($beast))->toBe(12);
    expect(TaskNodeCapacity::limit($this->gateway))->toBe(1);

    $this->gateway->update(['tasks_max' => 3]);
    expect(TaskNodeCapacity::limit($this->gateway->fresh()))->toBe(3);
});

it('claims the oldest waiting automatic task in FIFO order and replays lost claims by Idempotency-Key', function (): void {
    $this->gateway->update(['tasks_max' => 2]);

    $manual = createTaskViaApi($this, $this->project->id, ['title' => 'Manual task', 'mode' => 'manual']);
    $first = createTaskViaApi($this, $this->project->id, ['title' => 'First auto']);
    $second = createTaskViaApi($this, $this->project->id, ['title' => 'Second auto']);

    // Missing Idempotency-Key is rejected.
    $this->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertUnprocessable();

    // First claim takes the oldest automatic task, skipping the manual task.
    $claim1 = $this->withHeaders(['Idempotency-Key' => 'drive:claim-1'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertOk()
        ->json('data');

    expect($claim1['claimed'])->toBeTrue();
    expect($claim1['replayed'])->toBeFalse();
    expect($claim1['task']['id'])->toBe($first['id']);
    expect($claim1['task']['status'])->toBe('running');
    expect(Task::topLevel()->findOrFail($manual['id'])->groupStatus())->toBe(TaskGroupStatus::Todo);

    // Lost-claim replay with the same Idempotency-Key returns the same task without claiming the second.
    $replay = $this->withHeaders(['Idempotency-Key' => 'drive:claim-1'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertOk()
        ->json('data');

    expect($replay['claimed'])->toBeTrue();
    expect($replay['replayed'])->toBeTrue();
    expect($replay['task']['id'])->toBe($first['id']);
    expect(Task::topLevel()->findOrFail($second['id'])->groupStatus())->toBe(TaskGroupStatus::Todo);
});

it('handles 1-slot cross-task races and sets capacity_wait_reason when the Node is full', function (): void {
    // Default node limit is 1.
    $first = createTaskViaApi($this, $this->project->id, ['title' => 'First']);
    $second = createTaskViaApi($this, $this->project->id, ['title' => 'Second']);

    $claim1 = $this->withHeaders(['Idempotency-Key' => 'drive:race-1'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertOk()
        ->json('data');
    expect($claim1['claimed'])->toBeTrue();
    expect($claim1['task']['id'])->toBe($first['id']);

    // Second claim hits the 1-slot limit: does not fail the task, sets capacity_wait_reason.
    $claim2 = $this->withHeaders(['Idempotency-Key' => 'drive:race-2'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertOk()
        ->json('data');

    expect($claim2['claimed'])->toBeFalse();
    expect($claim2['status'])->toBe('node_full');
    expect($claim2['in_motion'])->toBe(1);
    expect($claim2['limit'])->toBe(1);

    $waiting = Task::topLevel()->findOrFail($second['id']);
    expect($waiting->groupStatus())->toBe(TaskGroupStatus::Todo);
    expect($waiting->capacity_wait_reason)->toContain('at capacity (1/1 tasks in motion)');
});

it('returns retryable 409 tasks.node_full on manual task:start when the Node is full', function (): void {
    $running = createTaskViaApi($this, $this->project->id, ['title' => 'Already running']);
    Task::topLevel()->findOrFail($running['id'])->update(['status' => TaskGroupStatus::Running]);

    $manual = createTaskViaApi($this, $this->project->id, ['title' => 'Manual start', 'mode' => 'manual']);

    $manualGroup = Task::topLevel()->findOrFail($manual['id']);
    $read = ['asleep' => false, 'hosts' => [$this->gateway->id => null]];

    try {
        app(TaskStart::class)->admitRead($manualGroup, 'operator', null, $read);
        test()->fail('Expected tasks.node_full exception.');
    } catch (ResourceOperationException $exception) {
        expect($exception->errorCode)->toBe('tasks.node_full');
        expect($exception->status)->toBe(409);
        expect($exception->details['retryable'] ?? null)->toBeTrue();
    }
});

it('accepts a claimed running task in copy provisioning without double-charging capacity', function (): void {
    // Limit is 1: claiming the task uses the 1 slot; provisioning it must NOT fail with tasks.node_full.
    $first = createTaskViaApi($this, $this->project->id, ['title' => 'Claimed task']);

    $claim = $this->withHeaders(['Idempotency-Key' => 'drive:handoff-1'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertOk()
        ->json('data');
    expect($claim['claimed'])->toBeTrue();

    $group = Task::topLevel()->findOrFail($first['id']);
    expect($group->groupStatus())->toBe(TaskGroupStatus::Running);
    expect(TaskNodeCapacity::inMotion($this->gateway->id))->toBe(1);

    // TaskProvisionIntent refuses an unrelated manual start (without matching claim key),
    // and accepts the driver's start with the matching claim key.
    expect(fn () => app(TaskProvisionIntent::class)->assertProvisionable($group))
        ->toThrow(ResourceOperationException::class);
    app(TaskProvisionIntent::class)->assertProvisionable($group, 'drive:handoff-1');

    // If provisioning fails after reservation (e.g., unreadable ID ranges), rollback leaves no orphan instance
    // and releaseClaimedGroup reverts the group to todo so the next claim succeeds.
    $read = ['asleep' => false, 'hosts' => [$this->gateway->id => null]];
    expect(fn () => app(TaskStart::class)->admitRead($group, 'driver', null, $read, claimKey: 'drive:handoff-1'))
        ->toThrow(ResourceOperationException::class, 'ID ranges');
    app(TaskStart::class)->releaseClaimedGroup($group->id, 'drive:handoff-1');

    expect($group->fresh()->groupStatus())->toBe(TaskGroupStatus::Todo);
    expect($group->fresh()->reserved_at)->toBeNull();
    expect($group->fresh()->taskable_id)->toBeNull();
    expect(TaskNodeCapacity::inMotion($this->gateway->id))->toBe(0);
    expect(Instance::query()->where('task_workspace_owner_id', $group->id)->exists())->toBeFalse();

    $nextClaim = $this->withHeaders(['Idempotency-Key' => 'drive:handoff-2'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertOk()
        ->json('data');
    expect($nextClaim['claimed'])->toBeTrue();
    expect($nextClaim['task']['id'])->toBe($first['id']);
});

it('promotes a todo task with a healthy copy to running when a subtask resumes, but not when the copy is failed or removing', function (): void {
    $healthyGroup = Task::topLevel()->create([
        'project_id' => $this->project->id,
        'title' => 'Healthy copy task',
        'brief' => driveBrief(),
        'status' => TaskGroupStatus::Todo,
        'capacity_wait_reason' => 'stale wait',
    ]);
    $healthySubtask = Task::query()->create([
        'parent_id' => $healthyGroup->id,
        'position' => 1,
        'title' => 'Subtask 1',
        'brief' => 'Do work',
        'status' => TaskStatus::Todo,
    ]);
    $healthyCopy = Instance::query()->create([
        'project_id' => $this->project->id,
        'node_id' => $this->gateway->id,
        'name' => "task-{$healthyGroup->id}",
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/workspace',
        'checkout_path' => "/srv/workspace-{$healthyGroup->id}",
        'task_workspace_owner_id' => $healthyGroup->id,
    ]);
    InstanceRuntime::query()->create([
        'instance_id' => $healthyCopy->id,
        'node_id' => $this->gateway->id,
        'incus_project' => 'default',
        'container_name' => "task-{$healthyGroup->id}",
        'bridge_address' => '10.200.0.11',
        'power_state' => InstanceRuntimePowerState::Running,
        'runtime_version' => 'v1',
        'agent_version' => 'v1',
    ]);
    $healthyGroup->taskable()->associate($healthyCopy);
    $healthyGroup->save();

    $this->patchJson("/api/v1/tasks/{$healthySubtask->id}", ['status' => 'running'])
        ->assertOk();

    $healthyGroup->refresh();
    expect($healthyGroup->groupStatus())->toBe(TaskGroupStatus::Running);
    expect($healthyGroup->capacity_wait_reason)->toBeNull();

    // Failed copy stays todo.
    $failedGroup = Task::topLevel()->create([
        'project_id' => $this->project->id,
        'title' => 'Failed copy task',
        'brief' => driveBrief(),
        'status' => TaskGroupStatus::Todo,
    ]);
    $failedSubtask = Task::query()->create([
        'parent_id' => $failedGroup->id,
        'position' => 1,
        'title' => 'Subtask 1',
        'brief' => 'Do work',
        'status' => TaskStatus::Todo,
    ]);
    $failedCopy = Instance::query()->create([
        'project_id' => $this->project->id,
        'node_id' => $this->gateway->id,
        'name' => "task-{$failedGroup->id}",
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/workspace',
        'checkout_path' => "/srv/workspace-{$failedGroup->id}",
        'failed_step' => 'provision',
        'error_code' => 'tasks.provision_failed',
        'task_workspace_owner_id' => $failedGroup->id,
    ]);
    InstanceRuntime::query()->create([
        'instance_id' => $failedCopy->id,
        'node_id' => $this->gateway->id,
        'incus_project' => 'default',
        'container_name' => "task-{$failedGroup->id}",
        'bridge_address' => '10.200.0.12',
        'power_state' => InstanceRuntimePowerState::Running,
        'runtime_version' => 'v1',
        'agent_version' => 'v1',
    ]);
    $failedGroup->taskable()->associate($failedCopy);
    $failedGroup->save();

    $this->patchJson("/api/v1/tasks/{$failedSubtask->id}", ['status' => 'running'])
        ->assertOk();
    expect($failedGroup->fresh()->groupStatus())->toBe(TaskGroupStatus::Todo);

    // Removing / non-active copy stays todo.
    $removingGroup = Task::topLevel()->create([
        'project_id' => $this->project->id,
        'title' => 'Removing copy task',
        'brief' => driveBrief(),
        'status' => TaskGroupStatus::Todo,
    ]);
    $removingSubtask = Task::query()->create([
        'parent_id' => $removingGroup->id,
        'position' => 1,
        'title' => 'Subtask 1',
        'brief' => 'Do work',
        'status' => TaskStatus::Todo,
    ]);
    $removingCopy = Instance::query()->create([
        'project_id' => $this->project->id,
        'node_id' => $this->gateway->id,
        'name' => "task-{$removingGroup->id}",
        'status' => InstanceState::Reserved,
        'checkout_path' => "/srv/workspace-{$removingGroup->id}",
        'task_workspace_owner_id' => $removingGroup->id,
    ]);
    InstanceRuntime::query()->create([
        'instance_id' => $removingCopy->id,
        'node_id' => $this->gateway->id,
        'incus_project' => 'default',
        'container_name' => "task-{$removingGroup->id}",
        'bridge_address' => '10.200.0.13',
        'power_state' => InstanceRuntimePowerState::Running,
        'runtime_version' => 'v1',
        'agent_version' => 'v1',
    ]);
    $removingGroup->taskable()->associate($removingCopy);
    $removingGroup->save();

    $this->patchJson("/api/v1/tasks/{$removingSubtask->id}", ['status' => 'running'])
        ->assertOk();
    expect($removingGroup->fresh()->groupStatus())->toBe(TaskGroupStatus::Todo);

    // Direct check for InstanceState::Removing on TaskResume.
    $removingCopy->status = InstanceState::Removing;
    $removingGroup->setRelation('taskable', $removingCopy);
    expect(TaskResume::hasHealthyCopy($removingGroup))->toBeFalse();
});

it('binds drive:<TASK_ID> claims, rejects mismatched replay scopes, orders FIFO by auto_queued_at, and skips assistance tasks', function (): void {
    $this->gateway->update(['tasks_max' => 5]);

    // Task A created first in backlog (not eligible yet).
    $taskA = createTaskViaApi($this, $this->project->id, ['title' => 'Older A', 'status' => 'backlog']);
    // Task B created later directly in todo+automatic (enters queue first).
    $taskB = createTaskViaApi($this, $this->project->id, ['title' => 'Newer B', 'status' => 'todo']);
    // Move A into todo later -> A must queue AFTER B.
    Task::topLevel()->whereKey($taskB['id'])->update(['auto_queued_at' => now()->subMinutes(5)]);
    $this->patchJson("/api/v1/tasks/{$taskA['id']}", ['status' => 'todo'])->assertOk();

    // Task C waiting for operator assistance must be skipped.
    $taskC = createTaskViaApi($this, $this->project->id, ['title' => 'Needs assistance', 'status' => 'todo']);
    Task::topLevel()->whereKey($taskC['id'])->update([
        'auto_queued_at' => now()->subMinutes(10),
        'assistance_requested' => true,
        'assistance_kind' => AssistanceKind::Failure->value,
    ]);

    // Unscoped FIFO claim skips C (assistance) and picks B (queued earlier than A).
    $claim1 = $this->withHeaders(['Idempotency-Key' => 'drive:fifo-1'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertOk()
        ->json('data');
    expect($claim1['task']['id'])->toBe($taskB['id']);

    // Replaying drive:fifo-1 with a different node_id scope returns 409 tasks.claim_key_conflict.
    $otherNode = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'other',
        'status' => 'active',
        'platform' => 'linux',
        'public_ssh_host' => '10.44.0.10',
        'wireguard_ip' => '10.44.0.10',
        'user' => 'orbit',
    ]));
    $this->withHeaders(['Idempotency-Key' => 'drive:fifo-1'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $otherNode->id])
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'tasks.claim_key_conflict');

    // Key drive:<TASK_ID> targets that specific task.
    $claimA = $this->withHeaders(['Idempotency-Key' => "drive:{$taskA['id']}"])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertOk()
        ->json('data');
    expect($claimA['task']['id'])->toBe($taskA['id']);
});

it('scans remaining eligible Nodes when the first Node is full', function (): void {
    // Node 1 (gateway) is full (limit 1).
    $running = createTaskViaApi($this, $this->project->id, ['title' => 'Busy on node 1']);
    Task::topLevel()->findOrFail($running['id'])->update(['status' => TaskGroupStatus::Running]);
    $waitingOnFull = createTaskViaApi($this, $this->project->id, ['title' => 'Waiting on node 1']);
    Task::topLevel()->whereKey($waitingOnFull['id'])->update(['auto_queued_at' => now()->subMinutes(10)]);

    // Node 2 has room (limit 1, 0 in motion).
    $node2 = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'worker-2',
        'status' => 'active',
        'platform' => 'linux',
        'public_ssh_host' => '10.44.0.11',
        'wireguard_ip' => '10.44.0.11',
        'user' => 'orbit',
    ]));
    $node2->forceFill(['instance_bridge' => '10.201.0.0/24'])->save();
    $project2 = Project::query()->create([
        'name' => 'app2',
        'slug' => 'app2',
        'repository_url' => 'https://github.com/example/app2.git',
        'default_branch' => 'main',
        'root' => 'public',
    ]);
    $default2 = Instance::query()->create([
        'project_id' => $project2->id,
        'node_id' => $node2->id,
        'name' => DefaultInstanceName::Name,
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/workspace',
        'branch' => 'main',
        'checkout_path' => '/srv/workspace-app2',
    ]);
    InstanceRuntime::query()->create([
        'instance_id' => $default2->id,
        'node_id' => $node2->id,
        'incus_project' => 'default',
        'container_name' => 'app2-default',
        'bridge_address' => '10.201.0.10',
        'power_state' => InstanceRuntimePowerState::Running,
        'runtime_version' => 'v1',
        'agent_version' => 'v1',
        'seed_commit' => str_repeat('b', 40),
        'seed_taken_at' => now(),
    ]);
    $waitingOnFree = createTaskViaApi($this, $project2->id, ['title' => 'Waiting on node 2']);

    $claim = $this->call('POST', '/api/v1/tasks/drive/claim', [], [], [], [
        'REMOTE_ADDR' => '10.44.0.2',
        'CONTENT_TYPE' => 'application/json',
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_IDEMPOTENCY_KEY' => 'drive:multi-node',
    ], '{}')
        ->assertOk()
        ->json('data');

    expect($claim['claimed'])->toBeTrue();
    expect($claim['node_id'])->toBe($node2->id);
    expect($claim['task']['id'])->toBe($waitingOnFree['id']);
    expect(Task::topLevel()->findOrFail($waitingOnFull['id'])->capacity_wait_reason)->toContain('at capacity');
});

it('rejects switching proof tasks to automatic, clears stale capacity_wait_reason, and enforces ceiling on settling->running', function (): void {
    $group = Task::topLevel()->create([
        'project_id' => $this->project->id,
        'title' => 'Proof warm copy',
        'brief' => driveBrief(),
        'status' => TaskGroupStatus::Todo,
        'mode' => TaskMode::Manual,
    ]);
    ProofWarmCopy::query()->create([
        'task_id' => $group->id,
        'node_id' => $this->gateway->id,
        'seed_commit' => str_repeat('a', 40),
        'seed_taken_at' => now(),
    ]);

    $this->patchJson("/api/v1/tasks/{$group->id}", ['mode' => 'automatic'])
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'tasks.proof_mode_locked');

    // Stale capacity_wait_reason clears when moving to manual or backlog.
    $waiting = createTaskViaApi($this, $this->project->id, ['title' => 'Waiting']);
    Task::topLevel()->whereKey($waiting['id'])->update(['capacity_wait_reason' => 'Node full']);
    $this->patchJson("/api/v1/tasks/{$waiting['id']}", ['mode' => 'manual'])
        ->assertOk()
        ->assertJsonPath('data.capacity_wait_reason', null);

    // Returning a settling group to running respects the Node ceiling.
    $running = createTaskViaApi($this, $this->project->id, ['title' => 'Occupies slot']);
    Task::topLevel()->findOrFail($running['id'])->update(['status' => TaskGroupStatus::Running]);
    $settling = createTaskViaApi($this, $this->project->id, ['title' => 'Settling']);
    Task::topLevel()->findOrFail($settling['id'])->update(['status' => TaskGroupStatus::Settling]);

    $this->patchJson("/api/v1/tasks/{$settling['id']}", ['status' => 'running'])
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'tasks.node_full');
});

it('exposes Idempotency-Key in the generated MCP tool for task:drive:claim', function (): void {
    $tools = json_decode((string) file_get_contents(resource_path('mcp/tools.json')), true, 512, JSON_THROW_ON_ERROR);
    $claimTool = collect($tools['tools'] ?? $tools)->firstWhere('path', '/api/v1/tasks/drive/claim');

    expect($claimTool)->not->toBeNull();
    expect($claimTool['header_inputs'] ?? [])->toContain('Idempotency-Key');
    expect($claimTool['input_schema']['required'] ?? [])->toContain('Idempotency-Key');
});

it('rejects JSON array bodies, enforces FIFO head on drive:<TASK_ID>, preserves released key identity, and clears wait reason on assistance', function (): void {
    $this->gateway->update(['tasks_max' => 2]);

    $taskA = createTaskViaApi($this, $this->project->id, ['title' => 'First A']);
    $taskB = createTaskViaApi($this, $this->project->id, ['title' => 'Second B']);
    Task::topLevel()->whereKey($taskA['id'])->update(['auto_queued_at' => now()->subSeconds(5)->format('Y-m-d H:i:s.u')]);

    // Literal JSON array body `[]` is rejected with 422 without claiming.
    $this->call('POST', '/api/v1/tasks/drive/claim', [], [], [], [
        'REMOTE_ADDR' => '10.44.0.2',
        'CONTENT_TYPE' => 'application/json',
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_IDEMPOTENCY_KEY' => 'drive:array-body',
    ], '[]')->assertUnprocessable();
    expect(Task::topLevel()->findOrFail($taskA['id'])->groupStatus())->toBe(TaskGroupStatus::Todo);

    // `drive:<B>` cannot jump ahead of older eligible task A.
    $this->withHeaders(['Idempotency-Key' => "drive:{$taskB['id']}"])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'tasks.claim_not_head');

    // Released key stays bound to its original task and scope (cannot switch to task B or another node).
    $this->withHeaders(['Idempotency-Key' => 'drive:release-bound'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertOk()
        ->assertJsonPath('data.task.id', $taskA['id']);
    app(TaskStart::class)->releaseClaimedGroup($taskA['id'], 'drive:release-bound');
    Task::topLevel()->whereKey($taskA['id'])->update(['mode' => TaskMode::Manual->value]);

    $this->withHeaders(['Idempotency-Key' => 'drive:release-bound'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'tasks.claim_key_conflict');

    // Assistance clears stale capacity_wait_reason.
    $groupB = Task::topLevel()->findOrFail($taskB['id']);
    $groupB->update(['capacity_wait_reason' => 'Node full']);
    TaskAssistance::apply($groupB, AssistanceKind::Failure, reason: 'Broken');
    expect($groupB->fresh()->capacity_wait_reason)->toBeNull();
});

it('preserves owed copy retry in RetryTaskCopyCreate when the Node is full', function (): void {
    $occupier = createTaskViaApi($this, $this->project->id, ['title' => 'Occupies slot']);
    Task::topLevel()->findOrFail($occupier['id'])->update(['status' => TaskGroupStatus::Running]);

    $waiting = createTaskViaApi($this, $this->project->id, ['title' => 'Needs retry']);
    $group = Task::topLevel()->findOrFail($waiting['id']);
    $group->update([
        'copy_create_failure' => ['operation_id' => 999, 'failed_step' => 'clone', 'error_code' => 'instance.clone_failed'],
    ]);

    app(RetryTaskCopyCreate::class, ['groupId' => $group->id, 'operationId' => 999])
        ->handle(app(StartTaskProvisionAction::class));

    $fresh = $group->fresh();
    expect($fresh->copy_create_failure)->not->toBeNull();
    expect($fresh->assistance_requested)->toBeFalse();
    expect($fresh->capacity_wait_reason)->toContain('at capacity');
});

it('releases claim and task atomically only for the matching claimant on keyed start refusal, and never masks backlog with node_full', function (): void {
    // Backlog task on a full Node must return tasks.not_todo, not tasks.node_full.
    $occupier = createTaskViaApi($this, $this->project->id, ['title' => 'Occupier']);
    Task::topLevel()->findOrFail($occupier['id'])->update(['status' => TaskGroupStatus::Running]);
    $backlog = createTaskViaApi($this, $this->project->id, ['title' => 'Backlog task', 'status' => 'backlog']);

    $this->postJson("/api/v1/tasks/{$backlog['id']}/start")
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'tasks.not_todo');

    // Free the slot and claim a task whose default instance is removed (so keyed start refuses with tasks.copy_source_unavailable).
    Task::topLevel()->findOrFail($occupier['id'])->update(['status' => TaskGroupStatus::Completed]);
    $claimed = createTaskViaApi($this, $this->project->id, ['title' => 'Will refuse start']);
    $this->withHeaders(['Idempotency-Key' => 'drive:keyed-rollback'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertOk()
        ->assertJsonPath('data.task.id', $claimed['id']);

    // An unrelated start with a different key is refused with tasks.already_claimed and does NOT release the reservation.
    $this->withHeaders(['Idempotency-Key' => 'manual:unrelated'])
        ->postJson("/api/v1/tasks/{$claimed['id']}/start")
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'tasks.already_claimed');
    expect(Task::topLevel()->findOrFail($claimed['id'])->groupStatus())->toBe(TaskGroupStatus::Running);

    // Matching claimant's start hits a deterministic pre-create refusal (missing seed, with source facts already captured so no git fetch runs)
    // and atomically releases both task and claim row.
    $this->project->forceFill(['source_facts_captured_at' => now()])->save();
    InstanceRuntime::query()->where('instance_id', $this->defaultInstance->id)->update(['seed_commit' => null]);
    $this->withHeaders(['Idempotency-Key' => 'drive:keyed-rollback'])
        ->postJson("/api/v1/tasks/{$claimed['id']}/start")
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'tasks.copy_source_unavailable');

    expect(Task::topLevel()->findOrFail($claimed['id'])->groupStatus())->toBe(TaskGroupStatus::Todo);
    expect(TaskDriveClaim::query()->where('idempotency_key', 'drive:keyed-rollback')->value('status'))->toBe('released');

    // Late start with the released drive:* key must NOT fall through as an ordinary manual todo start.
    InstanceRuntime::query()->where('instance_id', $this->defaultInstance->id)->update(['seed_commit' => str_repeat('a', 40)]);
    $this->withHeaders(['Idempotency-Key' => 'drive:keyed-rollback'])
        ->postJson("/api/v1/tasks/{$claimed['id']}/start")
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'tasks.already_claimed');

    // An ordinary eligible todo task with an unused `drive:` key (no recorded claim row) is allowed for manual start.
    $ordinaryTodo = createTaskViaApi($this, $this->project->id, ['title' => 'Manual with drive prefix', 'mode' => 'manual']);
    app(TaskProvisionIntent::class)->assertProvisionable(Task::topLevel()->findOrFail($ordinaryTodo['id']), 'drive:nightly');

    // Late releaseClaimedGroup after another retry already bound a copy leaves both the reserved task and its active claim untouched.
    $this->withHeaders(['Idempotency-Key' => 'drive:late-release'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id])
        ->assertOk();
    $group = Task::topLevel()->findOrFail($claimed['id']);
    $boundCopy = Instance::query()->create([
        'project_id' => $this->project->id,
        'node_id' => $this->gateway->id,
        'name' => "task-{$group->id}",
        'status' => InstanceState::Reserved,
        'checkout_path' => "/srv/workspace-bound-{$group->id}",
        'task_workspace_owner_id' => $group->id,
    ]);
    $group->taskable()->associate($boundCopy);
    $group->update(['status' => TaskGroupStatus::Reserved]);
    app(TaskStart::class)->releaseClaimedGroup($group->id, 'drive:late-release');
    expect($group->fresh()->groupStatus())->toBe(TaskGroupStatus::Reserved);
    expect(TaskDriveClaim::query()->where('idempotency_key', 'drive:late-release')->value('status'))->toBe('claimed');
});

it('resolves drive:<TASK_ID> to its own Node across two Nodes and prevents project_id from jumping FIFO on one Node', function (): void {
    $this->gateway->update(['tasks_max' => 2]);
    $projectB = Project::query()->create([
        'name' => 'app-b',
        'slug' => 'app-b',
        'repository_url' => 'https://github.com/example/app-b.git',
        'default_branch' => 'main',
        'root' => 'public',
    ]);
    $defaultB = Instance::query()->create([
        'project_id' => $projectB->id,
        'node_id' => $this->gateway->id,
        'name' => DefaultInstanceName::Name,
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/workspace',
        'branch' => 'main',
        'checkout_path' => '/srv/workspace-app-b',
    ]);
    InstanceRuntime::query()->create([
        'instance_id' => $defaultB->id,
        'node_id' => $this->gateway->id,
        'incus_project' => 'default',
        'container_name' => 'app-b-default',
        'bridge_address' => '10.200.0.20',
        'power_state' => InstanceRuntimePowerState::Running,
        'runtime_version' => 'v1',
        'agent_version' => 'v1',
        'seed_commit' => str_repeat('c', 40),
        'seed_taken_at' => now(),
    ]);

    $olderA = createTaskViaApi($this, $this->project->id, ['title' => 'Older project A']);
    Task::topLevel()->whereKey($olderA['id'])->update(['auto_queued_at' => now()->subMinutes(5)->format('Y-m-d H:i:s.u')]);
    // Requesting project B when project B has NO waiting tasks returns empty (both when Node has room and when Node is full),
    // never 409 tasks.claim_not_head or node_full.
    $this->withHeaders(['Idempotency-Key' => 'drive:empty-project-room'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id, 'project_id' => $projectB->id])
        ->assertOk()
        ->assertJsonPath('data.status', 'empty')
        ->assertJsonPath('data.claimed', false);

    $this->gateway->update(['tasks_max' => 0]);
    $this->withHeaders(['Idempotency-Key' => 'drive:empty-project-full'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id, 'project_id' => $projectB->id])
        ->assertOk()
        ->assertJsonPath('data.status', 'empty')
        ->assertJsonPath('data.claimed', false);
    $this->gateway->update(['tasks_max' => 2]);

    createTaskViaApi($this, $projectB->id, ['title' => 'Newer project B']);

    // Requesting project B cannot jump ahead of older project A on the same Node.
    $this->withHeaders(['Idempotency-Key' => 'drive:jump-project'])
        ->postJson('/api/v1/tasks/drive/claim', ['node_id' => $this->gateway->id, 'project_id' => $projectB->id])
        ->assertStatus(409)
        ->assertJsonPath('error.code', 'tasks.claim_not_head');

    // Second Node with its own task: drive:<TASK_ON_NODE_2> resolves to Node 2 and claims it cleanly without comparing against Node 1.
    $node2 = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'worker-3',
        'status' => 'active',
        'platform' => 'linux',
        'public_ssh_host' => '10.44.0.12',
        'wireguard_ip' => '10.44.0.12',
        'user' => 'orbit',
    ]));
    $node2->forceFill(['instance_bridge' => '10.202.0.0/24'])->save();
    $projectC = Project::query()->create([
        'name' => 'app-c',
        'slug' => 'app-c',
        'repository_url' => 'https://github.com/example/app-c.git',
        'default_branch' => 'main',
        'root' => 'public',
    ]);
    $defaultC = Instance::query()->create([
        'project_id' => $projectC->id,
        'node_id' => $node2->id,
        'name' => DefaultInstanceName::Name,
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/workspace',
        'branch' => 'main',
        'checkout_path' => '/srv/workspace-app-c',
    ]);
    InstanceRuntime::query()->create([
        'instance_id' => $defaultC->id,
        'node_id' => $node2->id,
        'incus_project' => 'default',
        'container_name' => 'app-c-default',
        'bridge_address' => '10.202.0.10',
        'power_state' => InstanceRuntimePowerState::Running,
        'runtime_version' => 'v1',
        'agent_version' => 'v1',
        'seed_commit' => str_repeat('d', 40),
        'seed_taken_at' => now(),
    ]);
    $taskOnNode2 = createTaskViaApi($this, $projectC->id, ['title' => 'Head on Node 2']);

    $this->call('POST', '/api/v1/tasks/drive/claim', [], [], [], [
        'REMOTE_ADDR' => '10.44.0.2',
        'CONTENT_TYPE' => 'application/json',
        'HTTP_ACCEPT' => 'application/json',
        'HTTP_IDEMPOTENCY_KEY' => "drive:{$taskOnNode2['id']}",
    ], '{}')
        ->assertOk()
        ->assertJsonPath('data.claimed', true)
        ->assertJsonPath('data.node_id', $node2->id)
        ->assertJsonPath('data.task.id', $taskOnNode2['id']);
});

it('serializes overlapping two-process 1-slot claim-vs-claim and claim-vs-manual-start without SQLITE_BUSY', function (): void {
    // Six PHP processes boot the Gateway here, a setup, two pairs of racing workers and a reset: 1 s of processor time and 1.6 s of wall clock in a four-worker run.
    TimeBudget::seconds(15);
    $tmpDir = sys_get_temp_dir().'/orbit-drive-race-'.bin2hex(random_bytes(6));
    mkdir($tmpDir, 0777, true);
    $dbPath = $tmpDir.'/gateway.sqlite';
    // The child processes open a migrated copy of the shared test database: migrating a file in a child took 1.4 to 3.3 s of the test's 5 s.
    MigratedDatabaseCopy::write($dbPath);

    try {
        $env = array_merge($_ENV, [
            'APP_ENV' => 'testing',
            'DB_CONNECTION' => 'sqlite',
            'DB_DATABASE' => $dbPath,
            'CACHE_STORE' => 'file',
            'CACHE_PREFIX' => 'race_'.basename($tmpDir),
        ]);

        $gatewayPath = var_export(base_path(), true);
        $setupScript = <<<PHP
<?php
require {$gatewayPath}.'/vendor/autoload.php';
\$app = require {$gatewayPath}.'/bootstrap/app.php';
\$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
\$node = App\Models\Node::withoutEvents(fn () => App\Models\Node::query()->forceCreate([
    'name' => 'race-node', 'status' => 'active', 'platform' => 'linux', 'architecture' => 'x86_64',
    'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit', 'tasks_max' => 1,
    'instance_bridge' => '10.210.0.0/24', 'ssh_host_fingerprint' => 'SHA256:race',
    'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'race-key',
]));
\$node->roles()->create(['role' => App\Domain\Nodes\RoleName::Gateway, 'status' => 'active']);
\$node->roles()->create(['role' => App\Domain\Nodes\RoleName::AppDev, 'status' => 'active']);
\$node->roles()->create(['role' => App\Domain\Nodes\RoleName::Swamp, 'status' => 'active']);
app(App\Domain\Tasks\TaskExtensionState::class)->enable();
\$project = App\Models\Project::query()->create([
    'name' => 'race', 'slug' => 'race', 'type' => App\Domain\Projects\ProjectType::LaravelPackage,
    'repository_url' => 'https://github.com/example/race.git',
    'default_branch' => 'main', 'root' => '.', 'source_facts_captured_at' => now(),
]);
\$default = App\Models\Instance::query()->create([
    'project_id' => \$project->id, 'node_id' => \$node->id, 'name' => App\Domain\Instances\DefaultInstanceName::Name,
    'status' => App\Domain\Instances\InstanceState::Active, 'branch' => 'main', 'checkout_path' => '/srv/workspace',
]);
App\Models\InstanceRuntime::query()->create([
    'instance_id' => \$default->id, 'node_id' => \$node->id, 'incus_project' => 'default',
    'container_name' => 'race-default', 'bridge_address' => '10.210.0.10',
    'power_state' => App\Domain\Instances\InstanceRuntimePowerState::Running,
    'runtime_version' => 'v1', 'agent_version' => 'v1', 'seed_commit' => str_repeat('a', 40), 'seed_taken_at' => now(),
    'seed_agent_digest' => App\Jobs\Instances\RefreshDefaultAgentInstructions::wanted(\$project),
]);
\$brief = "**Problem:**\n- Race.\n\n**Expected outcome:**\n- One wins.\n\n**Guardrails:**\n- Cap 1.\n\n**Proof:**\n- Test.";
\$t1 = App\Models\Task::topLevel()->create(['project_id' => \$project->id, 'title' => 'T1', 'brief' => \$brief, 'status' => App\Domain\Tasks\TaskGroupStatus::Todo, 'mode' => App\Domain\Tasks\TaskMode::Automatic]);
\$t2 = App\Models\Task::topLevel()->create(['project_id' => \$project->id, 'title' => 'T2', 'brief' => \$brief, 'status' => App\Domain\Tasks\TaskGroupStatus::Todo, 'mode' => App\Domain\Tasks\TaskMode::Automatic]);
\$t3 = App\Models\Task::topLevel()->create(['project_id' => \$project->id, 'title' => 'T3 Manual', 'brief' => \$brief, 'status' => App\Domain\Tasks\TaskGroupStatus::Todo, 'mode' => App\Domain\Tasks\TaskMode::Manual]);
echo json_encode(['node_id' => \$node->id, 't1' => \$t1->id, 't2' => \$t2->id, 't3' => \$t3->id]);
PHP;
        $setupFile = $tmpDir.'/setup.php';
        file_put_contents($setupFile, $setupScript);
        $setupOut = shell_exec(sprintf('DB_CONNECTION=sqlite DB_DATABASE=%s CACHE_STORE=file php %s', escapeshellarg($dbPath), escapeshellarg($setupFile)));
        $ids = json_decode((string) $setupOut, true, 512, JSON_THROW_ON_ERROR);

        $workerScript = <<<PHP
<?php
require {$gatewayPath}.'/vendor/autoload.php';
\$app = require {$gatewayPath}.'/bootstrap/app.php';
\$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
\$mode = \$argv[1];
\$arg2 = \$argv[2];
\$nodeId = (int) \$argv[3];
if (\$mode === 'claim') {
    \$res = app(App\Actions\Tasks\ClaimTaskDriveAction::class)->execute(\$arg2, \$nodeId);
    echo json_encode(['won' => \$res['claimed'], 'status' => \$res['status']]);
} else {
    \$group = App\Models\Task::topLevel()->findOrFail((int) \$arg2);
    \$read = [
        'asleep' => false,
        'hosts' => [
            \$nodeId => [
                'ranges' => new App\Domain\Instances\IsolatedIdRanges([100000, 100000000], []),
                'containers' => [],
            ],
        ],
        'agent' => ['digest' => App\Jobs\Instances\RefreshDefaultAgentInstructions::wanted(\$group->project)],
    ];
    try {
        config()->set('swamp.ssh_public_key', 'ssh-ed25519 '.base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('x', 32)));
        Illuminate\Support\Facades\Queue::fake();
        \$op = App\Domain\Tasks\TaskNodeCapacity::lock(\$nodeId, static fn () => app(App\Domain\Tasks\TaskStart::class)->admitRead(\$group, 'operator', null, \$read));
        echo json_encode(['won' => true, 'status' => 'reserved', 'operation_id' => \$op->id]);
    } catch (App\Domain\Shared\ResourceOperationException \$e) {
        echo json_encode(['won' => false, 'status' => \$e->errorCode === 'tasks.node_full' ? 'node_full' : \$e->errorCode]);
    }
}
PHP;
        $workerFile = $tmpDir.'/worker.php';
        file_put_contents($workerFile, $workerScript);

        $runPair = static function (array $cmd1, array $cmd2) use ($env): array {
            $pipes1 = $pipes2 = [];
            $p1 = proc_open($cmd1, [1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes1, base_path(), $env);
            $p2 = proc_open($cmd2, [1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes2, base_path(), $env);
            $out1 = stream_get_contents($pipes1[1]);
            $err1 = stream_get_contents($pipes1[2]);
            $out2 = stream_get_contents($pipes2[1]);
            $err2 = stream_get_contents($pipes2[2]);
            fclose($pipes1[1]);
            fclose($pipes1[2]);
            fclose($pipes2[1]);
            fclose($pipes2[2]);
            expect(proc_close($p1))->toBe(0, (string) $err1);
            expect(proc_close($p2))->toBe(0, (string) $err2);

            return [
                json_decode((string) $out1, true, 512, JSON_THROW_ON_ERROR),
                json_decode((string) $out2, true, 512, JSON_THROW_ON_ERROR),
            ];
        };

        // 1) Overlapping claim-vs-claim on 1-slot Node.
        [$r1, $r2] = $runPair(
            ['php', $workerFile, 'claim', 'drive:conc-1', (string) $ids['node_id']],
            ['php', $workerFile, 'claim', 'drive:conc-2', (string) $ids['node_id']],
        );
        expect(($r1['won'] ? 1 : 0) + ($r2['won'] ? 1 : 0))->toBe(1);
        expect(($r1['status'] === 'node_full' ? 1 : 0) + ($r2['status'] === 'node_full' ? 1 : 0))->toBe(1);

        // Reset T1 to completed so 1 slot is free again, then run 2) overlapping claim-vs-manual-start.
        $resetCmd = sprintf(
            'DB_CONNECTION=sqlite DB_DATABASE=%s php -r %s',
            escapeshellarg($dbPath),
            escapeshellarg("require {$gatewayPath}.'/vendor/autoload.php'; \$a = require {$gatewayPath}.'/bootstrap/app.php'; \$a->make(Illuminate\\Contracts\\Console\\Kernel::class)->bootstrap(); App\\Models\\Task::topLevel()->whereKey({$ids['t1']})->update(['status' => 'completed']);")
        );
        shell_exec($resetCmd);

        [$c1, $m1] = $runPair(
            ['php', $workerFile, 'claim', 'drive:conc-3', (string) $ids['node_id']],
            ['php', $workerFile, 'manual', (string) $ids['t3'], (string) $ids['node_id']],
        );
        expect(($c1['won'] ? 1 : 0) + ($m1['won'] ? 1 : 0))->toBe(1, json_encode([$c1, $m1]));
        expect(($c1['status'] === 'node_full' ? 1 : 0) + ($m1['status'] === 'node_full' ? 1 : 0))->toBe(1, json_encode([$c1, $m1]));
    } finally {
        @unlink($dbPath);
        @unlink($tmpDir.'/setup.php');
        @unlink($tmpDir.'/worker.php');
        @rmdir($tmpDir);
    }
});

it('keeps a group with an open tasks.copy_turn Operation counted in-motion when moved to settling or waiting_for_review', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'turn-cap-node',
        'status' => 'active',
        'platform' => 'linux',
        'public_ssh_host' => '10.44.0.88',
        'wireguard_ip' => '10.44.0.88',
        'user' => 'orbit',
        'tasks_max' => 1,
    ]));
    $project = Project::query()->create(['name' => 'turn-cap-proj', 'slug' => 'turn-cap-proj']);
    Instance::withoutEvents(fn (): Instance => Instance::query()->create([
        'project_id' => $project->id,
        'node_id' => $node->id,
        'name' => DefaultInstanceName::Name,
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/workspace',
    ]));
    $group = Task::query()->create([
        'project_id' => $project->id,
        'title' => 'Settling with open turn',
        'brief' => 'Brief',
        'status' => TaskGroupStatus::Settling,
        'mode' => TaskMode::Manual,
    ]);
    $copy = Instance::withoutEvents(fn (): Instance => Instance::query()->create([
        'project_id' => $project->id,
        'node_id' => $node->id,
        'name' => 'task-copy-turn',
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/task-copy-turn',
    ]));
    Task::withoutEvents(fn () => $group->forceFill([
        'taskable_type' => $copy->getMorphClass(),
        'taskable_id' => $copy->id,
    ])->save());
    Task::query()->create([
        'project_id' => $project->id,
        'title' => 'Waiting automatic task',
        'brief' => 'Brief',
        'status' => TaskGroupStatus::Todo,
        'mode' => TaskMode::Automatic,
    ]);
    $waiting = Task::query()->create([
        'project_id' => $project->id,
        'title' => 'Waiting automatic task',
        'brief' => 'Brief',
        'status' => TaskGroupStatus::Todo,
        'mode' => TaskMode::Automatic,
    ]);

    $op = Operation::query()->create([
        'kind' => OperationKinds::TasksCopyTurn,
        'status' => OperationStatus::Running->value,
        'target_type' => OperationKinds::TaskGroupTarget,
        'target_id' => $group->id,
        'triggered_by' => 'test',
        'input' => [],
    ]);

    expect(TaskNodeCapacity::inMotion($node->id))->toBe(1);

    $this->postJson('/api/v1/tasks/drive/claim', ['node_id' => $node->id], ['Idempotency-Key' => 'drive:open-turn-1'])
        ->assertOk()
        ->assertJsonPath('data.claimed', false)
        ->assertJsonPath('data.status', 'node_full');

    $op->update(['status' => OperationStatus::Succeeded->value]);
    expect(TaskNodeCapacity::inMotion($node->id))->toBe(0);
    expect($waiting->fresh()->status)->toBe(TaskGroupStatus::Todo);
});

it('refuses starting a copy turn for a non-in-motion healthy copy when the Node is at capacity', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'turn-admit-node',
        'status' => 'active',
        'platform' => 'linux',
        'public_ssh_host' => '10.44.0.89',
        'wireguard_ip' => '10.44.0.89',
        'user' => 'orbit',
        'tasks_max' => 1,
    ]));
    $node->forceFill(['instance_bridge' => '10.200.89.0/24'])->save();
    $project = Project::query()->create(['name' => 'turn-admit-proj', 'slug' => 'turn-admit-proj']);
    Instance::withoutEvents(fn (): Instance => Instance::query()->create([
        'project_id' => $project->id,
        'node_id' => $node->id,
        'name' => DefaultInstanceName::Name,
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/workspace',
    ]));
    // Occupy the single slot with another running task on the same Node.
    Task::query()->create([
        'project_id' => $project->id,
        'title' => 'Occupier',
        'brief' => 'Brief',
        'status' => TaskGroupStatus::Running,
        'mode' => TaskMode::Manual,
    ]);

    $settling = Task::query()->create([
        'project_id' => $project->id,
        'title' => 'Settling group with healthy copy',
        'brief' => 'Brief',
        'status' => TaskGroupStatus::Settling,
        'mode' => TaskMode::Manual,
    ]);
    $copy = Instance::withoutEvents(fn (): Instance => Instance::query()->create([
        'project_id' => $project->id,
        'node_id' => $node->id,
        'name' => 'task-copy-settling',
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/task-copy-settling',
        'task_workspace_owner_id' => $settling->id,
    ]));
    InstanceRuntime::query()->create([
        'instance_id' => $copy->id,
        'node_id' => $node->id,
        'incus_project' => 'default',
        'container_name' => 'task-copy-settling',
        'bridge_address' => '10.200.89.55',
        'power_state' => InstanceRuntimePowerState::Running,
        'runtime_version' => 'v1',
        'agent_version' => 'v1',
        'seed_commit' => str_repeat('a', 40),
        'seed_taken_at' => now(),
    ]);
    Task::withoutEvents(fn () => $settling->forceFill([
        'taskable_type' => $copy->getMorphClass(),
        'taskable_id' => $copy->id,
    ])->save());
    $subtask = Task::query()->create([
        'parent_id' => $settling->id,
        'position' => 1,
        'title' => 'Subtask 1',
        'brief' => 'Slice',
        'status' => TaskStatus::Running,
    ]);

    expect(fn () => app(StartTaskTurnAction::class)->execute(
        $settling->fresh(),
        new TaskTurnData(role: 'implementer', prompt: 'Continue', subtask: $subtask->id),
        'test',
        null,
    ))->toThrow(ResourceOperationException::class, 'is at capacity (1/1 tasks in motion)');
});

it('keeps a group with an unsettled ended=false copy turn counted in-motion and lets it reuse its slot', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'unsettled-turn-node',
        'status' => 'active',
        'platform' => 'linux',
        'public_ssh_host' => '10.44.0.90',
        'wireguard_ip' => '10.44.0.90',
        'user' => 'orbit',
        'tasks_max' => 1,
    ]));
    $project = Project::query()->create(['name' => 'unsettled-turn-proj', 'slug' => 'unsettled-turn-proj']);
    Instance::withoutEvents(fn (): Instance => Instance::query()->create([
        'project_id' => $project->id,
        'node_id' => $node->id,
        'name' => DefaultInstanceName::Name,
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/unsettled-default',
    ]));

    $group = Task::query()->create([
        'project_id' => $project->id,
        'title' => 'Settling with unsettled turn',
        'brief' => 'Brief',
        'status' => TaskGroupStatus::Settling,
        'mode' => TaskMode::Manual,
    ]);
    $copy = Instance::withoutEvents(fn (): Instance => Instance::query()->create([
        'project_id' => $project->id,
        'node_id' => $node->id,
        'name' => 'task-copy-unsettled',
        'status' => InstanceState::Active,
        'checkout_path' => '/srv/task-copy-unsettled',
        'task_workspace_owner_id' => $group->id,
    ]));
    Task::withoutEvents(fn () => $group->forceFill([
        'taskable_type' => $copy->getMorphClass(),
        'taskable_id' => $copy->id,
    ])->save());
    Task::query()->create([
        'project_id' => $project->id,
        'title' => 'Waiting automatic task',
        'brief' => 'Brief',
        'status' => TaskGroupStatus::Todo,
        'mode' => TaskMode::Automatic,
    ]);

    $unsettled = Operation::query()->create([
        'kind' => OperationKinds::TasksCopyTurn,
        'status' => OperationStatus::Failed->value,
        'target_type' => OperationKinds::TaskGroupTarget,
        'target_id' => $group->id,
        'triggered_by' => 'test',
        'input' => [],
        'state' => ['swamp_run_id' => 'run-123'],
        'result' => ['ended' => false],
    ]);

    // The unsettled ended=false turn keeps the 1-slot Node occupied for other tasks...
    expect(TaskNodeCapacity::inMotion($node->id))->toBe(1);
    $this->postJson('/api/v1/tasks/drive/claim', ['node_id' => $node->id], ['Idempotency-Key' => 'drive:unsettled-1'])
        ->assertOk()
        ->assertJsonPath('data.claimed', false)
        ->assertJsonPath('data.status', 'node_full');

    // ...while the same group can still reuse its already-counted slot for its settlement turn.
    expect(TaskNodeCapacity::inMotion($node->id, excludingGroupId: $group->id))->toBe(0);
    TaskNodeCapacity::assertRoom($node, excludingGroupId: $group->id);

    // Destroying the copy Instance releases the Node slot immediately even while the turn has ended=false.
    Task::withoutEvents(fn () => $group->forceFill([
        'status' => TaskGroupStatus::Cancelled,
        'taskable_type' => null,
        'taskable_id' => null,
    ])->save());
    $copy->delete();
    expect(TaskNodeCapacity::inMotion($node->id))->toBe(0);
});
