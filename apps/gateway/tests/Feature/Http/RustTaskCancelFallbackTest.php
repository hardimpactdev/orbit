<?php

declare(strict_types=1);

use App\Domain\Gateway\GatewayServingHost;
use App\Domain\Nodes\RoleName;
use App\Domain\Tasks\AssistanceKind;
use App\Infrastructure\Tasks\NativeTaskExecutionLock;
use App\Domain\Tasks\TaskAssistance;
use App\Domain\Tasks\TaskExtensionState;
use App\Domain\Tasks\TaskGroupStatus;
use App\Infrastructure\Tasks\RustTaskCancel;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Task;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;
use Tests\Support\MigratedDatabaseCopy;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    // The Rust writer's store pin needs a real SQLite file, as on a Gateway.
    $database = tempnam(sys_get_temp_dir(), 'orbit-task-cancel-fallback-');
    if ($database === false) {
        throw new RuntimeException('Could not create the SQLite fixture database.');
    }
    MigratedDatabaseCopy::write($database);
    config(['database.connections.sqlite.database' => realpath($database)]);
    DB::purge('sqlite');
    $this->beforeApplicationDestroyed(static function () use ($database): void {
        DB::purge('sqlite');
        @unlink($database);
    });
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'gateway', 'status' => 'active', 'platform' => 'linux',
        'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit']));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    app(GatewayServingHost::class)->remember($gateway);
    $this->withServerVariables(['REMOTE_ADDR' => '10.44.0.2']);
    app(TaskExtensionState::class)->enable();
    $project = Project::query()->create(['name' => 'orbit', 'slug' => 'orbit', 'repository_url' => 'https://github.com/hardimpactdev/orbit.git', 'default_branch' => 'main', 'root' => 'public']);
    $this->group = Task::query()->create(['project_id' => $project->id, 'title' => 'Backlog group', 'brief' => 'Brief', 'status' => TaskGroupStatus::Backlog]);
    $this->qualified = static fn (Task $group): bool => in_array(
        DB::scalar((string) file_get_contents(resource_path('tasks/cancel-qualification.sql')), [$group->id, $group->project_id], false), [1, '1'], true);
});

it('leaves a group that asks for assistance to PHP, which clears the request when the group ends', function (): void {
    expect(($this->qualified)($this->group))->toBeTrue();

    TaskAssistance::apply($this->group, AssistanceKind::Failure, reason: 'A retry failed.');

    expect(($this->qualified)($this->group->refresh()))->toBeFalse();
});

it('records the cancel in PHP when the writer socket has no listener, since nothing reached the writer', function (): void {
    config(['task_cancel.rust_socket' => '/tmp/ortc-'.bin2hex(random_bytes(4)).'.sock']);

    $response = $this->withHeader('Idempotency-Key', 'fallback-1')->postJson("/api/v1/tasks/{$this->group->id}/cancel")
        ->assertStatus(202)
        ->assertJsonPath('data.kind', 'tasks.cancel')
        ->assertJsonPath('data.status', 'succeeded');

    $operation = Operation::query()->findOrFail($response->json('data.id'));
    expect($operation->state['engine']['owner'] ?? null)->toBeNull()
        ->and($this->group->refresh()->status)->toBe(TaskGroupStatus::Cancelled);
});

it('answers no exchange, so PHP records, when nothing accepts the writer socket', function (): void {
    $exchange = new ReflectionMethod(RustTaskCancel::class, 'exchange');
    $lock = new NativeTaskExecutionLock(sys_get_temp_dir().'/orbit-task-cancel-fallback-locks-'.bin2hex(random_bytes(4)));
    $missing = '/tmp/ortc-'.bin2hex(random_bytes(4)).'.sock';

    expect($exchange->invoke(app(RustTaskCancel::class), $missing, $lock, $this->group->id, ['group_id' => $this->group->id]))
        ->toBeNull();
});
