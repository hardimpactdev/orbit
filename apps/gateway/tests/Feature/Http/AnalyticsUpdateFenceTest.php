<?php

declare(strict_types=1);

use App\Domain\Analytics\AnalyticsRoleSettingsRepository;
use App\Domain\Analytics\AnalyticsUpdateProjection;
use App\Domain\Analytics\PlausibleProcess;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationStatus;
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

it('projects the admitted version and releases the Process fence in the same terminal receipt', function (): void {
    $analytics = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'analytics', 'status' => 'active', 'platform' => 'linux',
        'public_ssh_host' => '10.44.0.2', 'wireguard_ip' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $analytics->roles()->create(['role' => RoleName::Analytics, 'status' => 'active']);
    $process = $analytics->processes()->create([
        'name' => PlausibleProcess::NAME, 'runtime' => 'docker', 'runtime_config' => ['image' => PlausibleProcess::IMAGE.':v3.2.0'],
        'restart_policy' => 'always', 'desired_state' => 'running', 'status' => 'active',
    ]);
    $operation = Operation::query()->create([
        'kind' => 'analytics.update', 'target_type' => 'node', 'target_id' => $analytics->id,
        'node_id' => $analytics->id, 'status' => 'running', 'input' => ['process_id' => $process->id,
            'previous_version' => '3.2.0', 'version' => '3.2.1', 'after' => ['command' => PlausibleProcess::Startup, 'mounts' => []]],
    ]);
    $time = now()->getTimestampMs();
    $operation->update(['state' => ['swamp_run_id' => 'engine-'.$operation->id, 'engine' => [
        'owner' => 'rust', 'receipt_plan' => ['kind' => 'analytics.update'], 'started_ms' => $time, 'finished_ms' => $time,
        'receipt_outcome' => ['status' => 'succeeded'],
    ]]]);
    $projection = app(AnalyticsUpdateProjection::class);

    expect(fn () => $projection->applyReceipt($operation))->toThrow(RuntimeException::class, 'analytics.receipt_outcome_invalid');
    expect($process->refresh()->runtime_config['image'])->toBe(PlausibleProcess::IMAGE.':v3.2.0');

    $operation->update(['lock_key' => 'process:'.$process->id]);
    $projection->applyReceipt($operation);
    $projection->applyReceipt($operation);

    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->lock_key)->toBeNull()
        ->and($operation->result)->toBe(['ready' => true, 'version' => '3.2.1', 'previous_version' => '3.2.0'])
        ->and($process->refresh()->runtime_config['image'])->toBe(PlausibleProcess::IMAGE.':v3.2.1')
        ->and(app(AnalyticsRoleSettingsRepository::class)->version($analytics))->toBe('3.2.1');
});
