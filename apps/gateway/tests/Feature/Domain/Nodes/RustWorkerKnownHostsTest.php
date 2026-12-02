<?php

declare(strict_types=1);

use App\Actions\Operations\ExpireOperationAction;
use App\Domain\Engine\EngineRun;
use App\Domain\Nodes\RustWorkerKnownHosts;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

it('keeps the file fenced across expiry and refuses competing publication and enrollment', function (): void {
    $worker = Node::query()->forceCreate([
        'name' => 'worker', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit', 'public_ssh_host' => '192.0.2.1',
    ]);
    $store = app(OperationStore::class);
    $operation = $store->create(RustWorkerKnownHosts::Kind, 'node', $worker->id, $worker->id,
        ['intent' => ['digest' => hash('sha256', '')]], 'node-pins', null,
        'worker_known_hosts:'.$worker->id, prepareNativeStart: false);
    $now = now()->getTimestampMs();
    $state = ['swamp_run_id' => EngineRun::runIdOf($operation->id), 'engine' => [
        'owner' => 'rust', 'plan' => 'worker_known_hosts.first_pin.v1', 'start_pending' => false,
        'started_ms' => $now - 20_000, 'deadline_ms' => $now - 10_000, 'budget_seconds' => 10,
    ]];
    $store->change($operation, ['status' => OperationStatus::Running, 'state' => $state, 'started_at' => now()->subHour()]);
    app(ExpireOperationAction::class)->execute($operation);
    app(RustWorkerKnownHosts::class)->settle($operation->id);

    expect($operation->refresh()->status)->toBe(OperationStatus::Running)
        ->and($operation->lock_key)->toBe('worker_known_hosts:'.$worker->id);
    foreach ([RustWorkerKnownHosts::Kind, 'node.add'] as $kind) {
        expect(fn () => $store->create($kind, 'node', $worker->id, $worker->id, [], 'operator', null))
            ->toThrow(ResourceOperationException::class, 'A worker publication still owns its file.');
    }

    $result = ['known_hosts_ready' => true, 'digest' => hash('sha256', '')];
    $state['engine']['finished_ms'] = $now;
    $state['engine']['node_outcome'] = ['status' => 'succeeded', 'result' => $result];
    $store->change($operation, ['state' => $state]);
    app(RustWorkerKnownHosts::class)->settle($operation->id);
    app(RustWorkerKnownHosts::class)->settle($operation->id);
    expect($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toBe($result)
        ->and($operation->lock_key)->toBeNull()
        ->and(Operation::query()->count())->toBe(1);
});

it('rolls back a selected first pin when its worker scope cannot be verified', function (): void {
    $makeNode = static fn (int $number): Node => Node::query()->forceCreate([
        'name' => 'pin-fixture-'.$number, 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
        'public_ssh_host' => '192.0.2.'.$number, 'wireguard_ip' => '10.44.0.'.$number,
    ]);
    $caller = $makeNode(1);
    $target = $makeNode(2);
    $worker = $makeNode(3);
    $caller->accessibleNodes()->attach($target);
    NodeRole::query()->forceCreate(['node_id' => $worker->id, 'role' => 'swamp', 'status' => 'active']);
    $public = base64_encode(pack('N', 11).'ssh-ed25519'.pack('N', 32).str_repeat('k', 32));
    config(['swamp.ssh_public_key' => 'ssh-ed25519 '.$public]);
    $environment = [
        'ORBIT_RUST_WORKER_KNOWN_HOSTS_PIN_NODE' => (string) $target->id,
        'ORBIT_RUST_WORKER_KNOWN_HOSTS_CALLER_NODE' => (string) $caller->id,
        'ORBIT_RUST_WORKER_KNOWN_HOSTS_SCOPE_FILE' => '',
    ];
    $previous = [];
    foreach ($environment as $key => $value) {
        $previous[$key] = getenv($key);
        putenv($key.'='.$value);
    }
    try {
        $this->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])
            ->postJson('/api/v1/nodes/'.$target->id.'/ssh-host-key', [
                'host' => $target->wireguard_ip, 'type' => 'ssh-ed25519', 'value' => $public,
            ])->assertConflict()->assertJsonPath('error.code', 'node.worker_known_hosts_unqualified');
    } finally {
        foreach ($previous as $key => $value) {
            putenv($value === false ? $key : $key.'='.$value);
        }
    }

    expect($target->refresh()->ssh_host_key)->toBeNull()
        ->and(Operation::query()->count())->toBe(0);
});
