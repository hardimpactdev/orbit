<?php

declare(strict_types=1);

use App\Console\Commands\EngineProcessCreateTargetCommand;
use App\Console\Commands\EngineProcessUpdateTargetCommand;
use App\Domain\Nodes\RoleName;
use App\Domain\Processes\ProcessOperationException;
use App\Domain\Processes\ProcessRuntimeManager;
use App\Models\Node;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

it('qualifies urlencoded Process creation fields without dropping POST parameters', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'process-node', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit',
    ]));
    $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);

    $formBody = http_build_query([
        'target_type' => 'node',
        'target_id' => (string) $node->id,
        'name' => 'worker',
        'runtime' => 'systemd',
        'command' => ['/bin/true'],
        'restart_policy' => 'on-failure',
        'working_directory' => '',
    ], '', '&', PHP_QUERY_RFC3986);

    $envelope = json_encode([
        'raw_body' => $formBody,
        'content_type' => 'application/x-www-form-urlencoded; charset=utf-8',
        'caller_node_id' => $node->id,
        'resolved_target_id' => null,
    ], JSON_THROW_ON_ERROR);

    /** @var array{status: int, body: array<string, mixed>}|null $outcome */
    $outcome = app()->call([app(EngineProcessCreateTargetCommand::class), 'evaluate'], ['raw' => $envelope]);

    expect($outcome)->not->toBeNull()
        ->and($outcome['status'])->toBe(200)
        ->and($outcome['body']['created'])->toBeTrue()
        ->and($outcome['body']['node_id'])->toBe($node->id)
        ->and($outcome['body']['process_attributes']['name'])->toBe('worker')
        ->and($outcome['body']['process_attributes']['runtime'])->toBe('systemd')
        ->and($outcome['body']['process_attributes']['restart_policy'])->toBe('on-failure')
        ->and($outcome['body']['process_attributes']['working_directory'])->toBe('/home/orbit')
        ->and($outcome['body']['process_attributes']['runtime_config']['command'])->toBe(['/bin/true']);
    $this->assertDatabaseCount('processes', 0);
    $this->assertDatabaseCount('operations', 0);
});

it('preserves query parameters and urlencoded fields when qualifying Process updates', function (): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'process-update-node', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit',
    ]));
    $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $process = Process::query()->create([
        'owner_type' => Node::class,
        'owner_id' => $node->id,
        'name' => 'worker',
        'runtime' => 'systemd',
        'runtime_config' => ['command' => ['/bin/true']],
        'restart_policy' => 'never',
        'desired_state' => 'stopped',
        'status' => 'active',
        'keep_alive' => true,
        'restart_on_deploy' => true,
    ]);

    $envelope = json_encode([
        'process_id' => $process->id,
        'raw_body' => '{}',
        'content_type' => 'application/json',
        'query_string' => 'keep_alive=0&restart_policy=always',
        'caller_node_id' => $node->id,
    ], JSON_THROW_ON_ERROR);

    /** @var array{status: int, body: array<string, mixed>}|null $outcome */
    $outcome = app()->call([app(EngineProcessUpdateTargetCommand::class), 'evaluate'], ['raw' => $envelope]);

    expect($outcome)->not->toBeNull()
        ->and($outcome['status'])->toBe(200)
        ->and($outcome['body']['update_attributes']['keep_alive'])->toBeFalse()
        ->and($outcome['body']['update_attributes']['restart_policy'])->toBe('always');

    $invalidQueryEnvelope = json_encode([
        'process_id' => $process->id,
        'raw_body' => '{}',
        'content_type' => 'application/json',
        'query_string' => 'keep_alive=not-a-bool',
        'caller_node_id' => $node->id,
    ], JSON_THROW_ON_ERROR);

    /** @var array{status: int, body: object}|null $invalidOutcome */
    $invalidOutcome = app()->call([app(EngineProcessUpdateTargetCommand::class), 'evaluate'], ['raw' => $invalidQueryEnvelope]);

    expect($invalidOutcome)->not->toBeNull()
        ->and($invalidOutcome['status'])->toBe(422);

    $formEnvelope = json_encode([
        'process_id' => $process->id,
        'raw_body' => 'restart_policy=on-failure',
        'content_type' => 'application/x-www-form-urlencoded',
        'query_string' => 'keep_alive=0',
        'caller_node_id' => $node->id,
    ], JSON_THROW_ON_ERROR);

    /** @var array{status: int, body: array<string, mixed>}|null $formOutcome */
    $formOutcome = app()->call([app(EngineProcessUpdateTargetCommand::class), 'evaluate'], ['raw' => $formEnvelope]);

    expect($formOutcome)->not->toBeNull()
        ->and($formOutcome['status'])->toBe(200)
        ->and($formOutcome['body']['update_attributes']['keep_alive'])->toBeFalse()
        ->and($formOutcome['body']['update_attributes']['restart_policy'])->toBe('on-failure');
    $this->assertDatabaseCount('operations', 0);
});

it('returns the public release check failure from the Process qualifier', function (bool $update): void {
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'process-node', 'status' => 'active', 'platform' => 'linux',
        'wireguard_ip' => '10.44.0.9', 'public_ssh_host' => '10.44.0.9', 'user' => 'orbit',
    ]));
    $node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $body = [
        'target_type' => 'node', 'target_id' => $node->id, 'name' => 'worker',
        'runtime' => 'systemd', 'command' => ['/bin/true'],
    ];
    $envelope = ['caller_node_id' => $node->id];
    if ($update) {
        $process = Process::query()->create([
            'owner_type' => Node::class, 'owner_id' => $node->id, 'name' => 'worker',
            'runtime' => 'systemd', 'runtime_config' => ['command' => ['/bin/true']],
            'restart_policy' => 'never', 'desired_state' => 'running', 'status' => 'active',
        ]);
        $envelope['process_id'] = $process->id;
        $body = ['restart_policy' => 'always'];
    }
    $envelope['raw_body'] = json_encode($body, JSON_THROW_ON_ERROR);
    $failure = new ProcessOperationException('start', 'process.start_failed', 'The release check failed.');
    $this->mock(ProcessRuntimeManager::class)->expects('assertCanStart')->andThrow($failure);
    $command = $update ? EngineProcessUpdateTargetCommand::class : EngineProcessCreateTargetCommand::class;
    $reply = app()->call([app($command), 'evaluate'], ['raw' => json_encode($envelope, JSON_THROW_ON_ERROR)]);
    $expected = $failure->render(request());
    expect($reply['status'])->toBe(502)
        ->and($reply['body'])->toEqual($expected->getData());
    $this->assertDatabaseCount('operations', 0);
})->with(['create' => false, 'update' => true]);
