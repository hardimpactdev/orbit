<?php

declare(strict_types=1);

use App\Domain\Instances\DefaultInstanceName;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Domain\Tasks\TaskNodeCapacity;
use App\Domain\Tasks\TaskProvisionIntent;
use App\Domain\Tasks\TaskResume;
use App\Domain\Tasks\TaskStart;
use App\Domain\Tasks\TaskStatus;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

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

    // TaskProvisionIntent accepts a claimed running task with no taskable yet.
    app(TaskProvisionIntent::class)->assertProvisionable($group);

    // And if provisioning fails after reservation (e.g., unreadable ID ranges), rollback leaves no orphan instance.
    $read = ['asleep' => false, 'hosts' => [$this->gateway->id => null]];
    expect(fn () => app(TaskStart::class)->admitRead($group, 'driver', null, $read))
        ->toThrow(ResourceOperationException::class, 'ID ranges');

    expect($group->fresh()->taskable_id)->toBeNull();
    expect(Instance::query()->where('task_workspace_owner_id', $group->id)->exists())->toBeFalse();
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
