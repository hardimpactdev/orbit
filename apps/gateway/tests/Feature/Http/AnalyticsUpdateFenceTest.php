<?php

declare(strict_types=1);

use App\Domain\Analytics\PlausibleProcess;
use App\Domain\Nodes\RoleName;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

it('refuses analytics update while the Plausible Process or Analytics role is held', function (string $kind): void {
    $gateway = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'gateway', 'status' => 'active', 'platform' => 'linux',
        'public_ssh_host' => '10.44.0.1', 'wireguard_ip' => '10.44.0.1', 'user' => 'orbit',
    ]));
    $gateway->roles()->create(['role' => RoleName::Gateway, 'status' => 'active']);
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'analytics', 'status' => 'active', 'platform' => 'linux',
        'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $node->roles()->create(['role' => RoleName::Analytics, 'status' => 'active']);
    $process = $node->processes()->create([
        'name' => PlausibleProcess::NAME, 'runtime' => 'docker', 'runtime_config' => ['image' => PlausibleProcess::IMAGE.':v3.2.0'],
        'restart_policy' => 'always', 'desired_state' => 'running', 'status' => 'active',
    ]);
    $role = str_starts_with($kind, 'node.');
    Operation::query()->create([
        'kind' => $kind, 'target_type' => $role ? 'node' : 'process', 'target_id' => $role ? $node->id : $process->id,
        'node_id' => $node->id, 'status' => 'running', 'input' => $role ? ['role' => RoleName::Analytics->value] : [],
    ]);

    $this->withServerVariables(['REMOTE_ADDR' => $gateway->wireguard_ip])
        ->postJson('/api/v1/analytics/update', ['version' => '3.2.1'])
        ->assertConflict()->assertJsonPath('error.code', 'operation.target_busy');
    $this->assertDatabaseCount('operations', 1);
})->with(['process.restart', 'node.role_converge', 'node.role_remove']);
