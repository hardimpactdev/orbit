<?php

declare(strict_types=1);

use App\Domain\Nodes\RoleName;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

it('uses the stock container Schedule refusal when the Rust plan is off', function (bool $selected, int $status, string $code): void {
    config([
        'orbit.rust_families' => '',
        'orbit.rust_engine_socket' => '',
        'orbit.rust_receipt_plans' => $selected ? ['schedule.container'] : [],
    ]);
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'schedule-dev', 'platform' => 'linux', 'status' => 'active', 'user' => 'orbit',
        'wireguard_ip' => '10.44.0.8', 'public_ssh_host' => '10.44.0.8',
    ]));
    $node->forceFill(['instance_bridge' => '10.253.0.0/24'])->saveQuietly();
    $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $node->accessibleNodes()->attach($node);

    $project = Project::query()->create([
        'name' => 'Schedule test', 'slug' => 'schedule-test',
        'repository_url' => 'https://github.com/example/schedule-test.git',
    ]);
    $instance = Instance::withoutEvents(fn (): Instance => Instance::query()->create([
        'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'schedule-test',
        'checkout_path' => '/srv/workspace', 'status' => 'active', 'provisioning_step' => 'active',
    ]));
    $instance->runtime()->create([
        'node_id' => $node->id, 'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$instance->id,
        'bridge_address' => '10.253.0.2', 'power_state' => 'running', 'runtime_version' => 'test', 'agent_version' => 'test',
    ]);

    $response = $this->withServerVariables(['REMOTE_ADDR' => $node->wireguard_ip])
        ->postJson('/api/v1/schedules', [
            'target_type' => 'instance', 'target_id' => $instance->id,
            'name' => 'cleanup', 'calendar' => 'hourly', 'command' => 'php artisan model:prune',
        ])
        ->assertStatus($status)
        ->assertJsonPath('error.code', $code);

    if (! $selected) {
        $response->assertJsonPath('error.message', 'Creating container Schedules is not available yet; migrated Schedules support list, show and logs.');
    }

    $this->assertDatabaseCount(Schedule::class, 0);
    $this->assertDatabaseCount(Operation::class, 0);
})->with([
    'all switches off' => [false, 409, 'schedule.target_unsupported'],
    'plan selected without a worker' => [true, 503, 'schedule.target_unavailable'],
]);
