<?php

declare(strict_types=1);

use App\Actions\GatewayReleases\WaitForGatewayReleaseIdleAction;
use App\Actions\Instances\StartInstanceCompleteAction;
use App\Actions\Operations\CancelOperationAction;
use App\Actions\Operations\ExpireOperationAction;
use App\Domain\Certificates\LeafCertificateSigner;
use App\Domain\Engine\Engine;
use App\Domain\Engine\MachineBus;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\CloneStage;
use App\Domain\Instances\ContainerDestroyExecutionCopies;
use App\Domain\Instances\ContainerModelRoute;
use App\Domain\Instances\DevelopmentInstanceCreateProjection;
use App\Domain\Instances\InstanceCompleteProjection;
use App\Domain\Instances\InstanceLifecycleContributions;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Instances\PreparedCompleteServices;
use App\Domain\Instances\RustInstanceAdmission;
use App\Domain\Instances\RustInstanceCompleteServices;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationBudgetTable;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Projects\ProjectType;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentView\WebSocketClient;
use App\Infrastructure\AgentView\WebSocketEndpoint;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Models\Activity;
use App\Models\Instance;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Models\ProcessDefinition;
use App\Models\Route;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Facades\Queue;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

uses(LazilyRefreshDatabase::class);

require_once __DIR__.'/ContainerInstanceHelpers.php';

beforeEach(function (): void {
    Queue::fake();
    Http::preventStrayRequests();
    $swamp = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'control', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.209', 'public_ssh_host' => '10.44.0.209', 'user' => 'orbit',
        'ssh_host_key_type' => 'ssh-ed25519', 'ssh_host_key' => 'fixture-public-key',
    ]));
    $swamp->roles()->create(['role' => RoleName::Swamp, 'status' => 'active']);
    app(ExtensionStore::class)->set('conn', true);
    app()->instance(ContainerModelRoute::class, new class implements ContainerModelRoute
    {
        public function assertReady(): void {}

        public function origin(): string
        {
            return 'http://10.44.0.3:8318';
        }

        public function key(): string
        {
            return 'placeholder-model-key';
        }
    });
    $this->mock(LeafCertificateSigner::class)->shouldReceive('rootCertificate')->andReturn('root-certificate');
    app()->instance(WebSocketClient::class, $this->completionVault = completionVault());
    config(['swamp.address' => 'swamp.test', 'swamp.ca_path' => '/tmp/ca.pem', 'swamp.run_token' => 'run-token']);
});

/**
 * A routed clone between its two Operations, as a create that ends at registration leaves it: `source_resolved` with its starting
 * commit, its container running and its T3 server registered; its create succeeded.
 *
 * @return array{0: Instance, 1: Operation}
 */
function clonePendingCompletion(bool $registered = true): array
{
    $node = containerDefaultNode();
    $node->update(['tld' => 'beast.test']);
    $project = containerDefaultProject(ProjectType::LaravelApp, '8.5');
    $seed = containerCreate($project, $node);
    $seed->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => 'seed-run']])->save();
    app(DevelopmentInstanceCreateProjection::class)->apply($seed, ['status' => 'succeeded', 'run_id' => 'seed-run', 'started_at' => now()->toIso8601String(),
        'finished_at' => now()->toIso8601String(), 'result' => ['instance_id' => $seed->target_id, 'ready' => true, 'commit' => str_repeat('c', 40)]]);
    $create = containerCreate($project, $node, 'feature');
    $create->forceFill(['status' => OperationStatus::Succeeded, 'finished_at' => now(), 'lock_key' => null])->save();
    $instance = Instance::query()->findOrFail($create->target_id);
    $instance->update(['status' => InstanceState::SourceResolved, 'starting_commit' => str_repeat('a', 40), 'provisioning_step' => 'php-selected']);
    InstanceRuntime::query()->where('instance_id', $instance->id)->firstOrFail()->update(['power_state' => InstanceRuntimePowerState::Running]);
    if ($registered) {
        ConnEnvironment::query()->forceCreate(['environment_id' => 'env-feature', 'label' => 'tool / feature', 'url' => 'http://10.44.0.7:3800',
            'node_id' => $node->id, 'instance_id' => $instance->id, 'admin_session' => 'session', 'admin_session_expires_at' => now()->addDays(20),
            'registered_at' => now()]);
    }

    return [$instance->refresh(), $create];
}

/** Admits the completion and binds a run to it, as the native start would. */
function runningCompletion(Instance $instance): Operation
{
    $operation = app(StartInstanceCompleteAction::class)->execute($instance);
    $operation->forceFill(['status' => 'running', 'state' => [...($operation->state ?? []), 'swamp_run_id' => 'complete-run']])->save();

    return $operation->refresh();
}

it('projects the signed services outcome through Complete and refuses expired qualification reads', function (): void {
    [$instance] = clonePendingCompletion();
    $operation = runningCompletion($instance);
    $at = now()->getTimestampMs();
    $operation->forceFill(['state' => [
        ...$operation->state,
        'swamp_run_id' => 'engine-'.$operation->id,
        'engine' => ['owner' => 'rust', 'started_ms' => $at, 'finished_ms' => $at + 1,
            'receipt_plan' => ['kind' => 'instance.complete'],
            'receipt_outcome' => ['status' => 'failed', 'timed_out' => false, 'failed_step' => 'write-unit']],
    ]])->save();

    app(RustReceiptSettlement::class)->apply($operation->id);

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('instance.create_workspace_failed')
        ->and($operation->result['failed_step'])->toBe('workspace')
        ->and($operation->lock_key)->toBeNull()
        ->and($instance->refresh()->status)->toBe(InstanceState::SourceResolved)
        ->and(app(RustReceiptPlan::class)->read($instance->node_id, ['must-not-send' => ['file.stat', []]], hrtime(true) / 1e9 - 1))->toBeNull();
});

it('projects only the captured member diagnostic from the signed Complete outcome', function (bool $matching): void {
    [$instance] = clonePendingCompletion();
    ProcessDefinition::query()->create(['project_id' => $instance->project_id, 'name' => 'worker', 'environments' => ['development'],
        'spec' => ['runtime' => 'systemd', 'command' => ['/bin/false']]]);
    $operation = runningCompletion($instance);
    $member = $operation->input['direct_provisioning']['container']['processes'][0];
    $failure = ['process_id' => $member['id'] + (int) ! $matching, 'unit' => $member['name'],
        'ActiveState' => 'failed', 'SubState' => 'failed', 'Result' => 'exit-code', 'ExecMainStatus' => 42, 'NRestarts' => 0];
    $at = now()->getTimestampMs();
    $operation->forceFill(['state' => [
        ...$operation->state,
        'swamp_run_id' => 'engine-'.$operation->id,
        'engine' => ['owner' => 'rust', 'started_ms' => $at, 'finished_ms' => $at + 1,
            'receipt_plan' => ['kind' => 'instance.complete'],
            'receipt_outcome' => ['status' => 'failed', 'timed_out' => false, 'failed_step' => 'check-unit', 'process_failure' => $failure]],
    ]])->save();

    app(RustReceiptSettlement::class)->apply($operation->id);

    expect($operation->refresh()->error_code)->toBe($matching ? 'instance.container_process_inactive' : 'instance.complete_check_failed')
        ->and($operation->result['process_failure'] ?? null)->toBe($matching ? $failure : null)
        ->and(data_get($operation->result, 'recovery.retry.requires'))->toBe($matching ? 'project_process_definition' : null)
        ->and($operation->lock_key)->toBeNull()
        ->and($instance->refresh()->status)->toBe(InstanceState::SourceResolved);
})->with([true, false]);

it('plans guarded workspace changes for shared paths and a nested Laravel runtime', function (): void {
    $paths = [
        '/workspace' => ['directory', 33, '0755', 2, ['artisan', 'script', 'bootstrap', 'symlink', 'hard']],
        '/workspace/artisan' => ['file', 2750, '0664', 1, []],
        '/workspace/script' => ['file', 33, '4755', 1, []],
        '/workspace/bootstrap' => ['directory', 2750, '0770', 2, ['cache']],
        '/workspace/bootstrap/cache' => ['directory', 2750, '0770', 2, []],
        '/workspace/symlink' => ['symlink', 33, '0777', 1, []],
        '/workspace/hard' => ['file', 33, '0644', 2, []],
    ];
    $inode = array_flip(array_keys($paths));
    $read = static function (array $requests) use ($paths, $inode): array {
        $answers = [];
        foreach ($requests as $key => [$action, $input]) {
            $path = $input['path'];
            [$kind, $uid, $mode, $links, $names] = $paths[$path];
            $answers[$key] = $action === 'file.read'
                ? ['type' => $kind, 'listing' => ['truncated' => false, 'names' => $names]]
                : ['status' => 'revision', 'kind' => $kind, 'metadata' => ['mode' => $mode, 'uid' => $uid, 'links' => $links,
                    'revision' => ['device' => 1, 'inode' => $inode[$path], 'ctime_unix_seconds' => 1, 'ctime_nanoseconds' => 2]]];
        }

        return $answers;
    };
    $workspace = new ReflectionMethod(RustInstanceCompleteServices::class, 'workspace');
    $plan = $workspace->invoke(app(RustInstanceCompleteServices::class), $read, [], '/workspace');
    $changes = collect($plan)->pluck('input')->keyBy('path');

    expect($changes->all())->toHaveCount(5)
        ->and($changes['/workspace'])->toMatchArray(['uid' => 2750, 'mode' => '0775'])
        ->and($changes['/workspace/script'])->toMatchArray(['uid' => 2750, 'mode' => '0775'])
        ->and($changes['/workspace/bootstrap/cache'])->toMatchArray(['uid' => 33, 'mode' => '0770'])
        ->and($changes['/workspace/symlink'])->not->toHaveKey('mode')
        ->and($changes['/workspace/hard'])->not->toHaveKey('uid')
        ->and($changes['/workspace/hard']['mode'])->toBe('0664')
        ->and($changes['/workspace/hard']['from_revision']['inode'])->toBe($inode['/workspace/hard']);
});

it('keeps the original Create caller when its handover targets a different Node', function (): void {
    $create = new Operation;
    $create->forceFill(['node_id' => 2, 'triggered_by' => 'node:1']);
    $binding = new ReflectionMethod(RustInstanceCompleteServices::class, 'admittedCaller');

    expect($binding->invoke(null, $create, 'node:1'))->toBeTrue()
        ->and($binding->invoke(null, $create, 'node:2'))->toBeFalse()
        ->and($binding->invoke(null, $create, null))->toBeFalse()
        ->and($binding->invoke(null, $create, 'node:01'))->toBeFalse();
});

it('keeps the Process workspace environment directive without admitting private Process files', function (): void {
    $scope = new ReflectionMethod(RustInstanceCompleteServices::class, 'supportedProcess');
    $check = fn (array $process): bool => $scope->invoke(app(RustInstanceCompleteServices::class), $process);
    $process = ['id' => 1, 'name' => 'orbit-process-1-sleep.service', 'desired' => 'running', 'environment' => null,
        'content' => "EnvironmentFile=-/srv/workspace/.env\nExecStart=\"/usr/bin/sleep\" \"infinity\"\n"];

    expect($check($process))->toBeTrue()
        ->and($check([...$process, 'environment' => '/etc/orbit/processes/1/private.env']))->toBeFalse()
        ->and($check([...$process, 'content' => $process['content']."EnvironmentFile=/another.env\n"]))->toBeFalse()
        ->and($check([...$process, 'content' => str_replace('workspace/.env', 'workspace/.other', $process['content'])]))->toBeFalse();
});

it('qualifies the prepared store through both confined runtime recipe aliases', function (): void {
    $directory = static fn (array $names): array => ['type' => 'directory', 'listing' => ['names' => $names, 'truncated' => false]];
    $link = static fn (string $target): array => ['type' => 'symlink', 'listing' => ['target' => $target]];
    $read = static function (array $requests) use ($directory, $link): array {
        $answers = [];
        foreach ($requests as $key => [$action, $input]) {
            $answers[$key] = match ($input['path']) {
                '/opt/orbit-runtime/release/vite-plus-home' => $link('/opt/orbit-runtime/vite-plus/recipe'),
                '/opt/orbit-runtime/vite-plus/recipe/js_runtime/node' => $directory(['24.22.1']),
                '/opt/orbit-runtime/vite-plus/recipe/js_runtime/node/24.22.1/bin/node' => ['kind' => 'file'],
                '/var/lib/orbit/vite-plus-home/js_runtime/node/24.22.1' => $directory(['bin']),
                default => throw new RuntimeException('Unexpected qualification read.'),
            };
        }

        return $answers;
    };
    $scope = new ReflectionMethod(RustInstanceCompleteServices::class, 'preparedStore');
    $services = app(RustInstanceCompleteServices::class);
    $prepared = ['store' => $directory(['node']), 'node' => $directory(['24.22.1']), 'runtime' => $link('release')];

    expect($scope->invoke($services, $read, [], $prepared))->toBeTrue()
        ->and($scope->invoke($services, $read, [], [...$prepared, 'store' => $link('/not-private')]))->toBeFalse()
        ->and($scope->invoke($services, $read, [], [...$prepared, 'runtime' => $link('/unrelated')]))->toBeFalse();
});

it('stages an inherited store with an exact exchange guard and cleanup after staging', function (): void {
    $store = '/var/lib/orbit/vite-plus-home/js_runtime';
    $revision = ['device' => 1, 'inode' => 2, 'ctime_unix_seconds' => 3, 'ctime_nanoseconds' => 4];
    $directory = static fn (array $names = []): array => ['type' => 'directory', 'listing' => ['names' => $names, 'truncated' => false]];
    $read = static function (array $requests) use ($directory, $store, $revision): array {
        $answers = [];
        foreach ($requests as $key => [$action, $input]) {
            $answers[$key] = match ($input['path']) {
                $store.'.complete-12' => ['state' => 'absent'],
                dirname($store) => ['kind' => 'directory', 'metadata' => ['uid' => 2750, 'gid' => 33, 'mode' => '2770']],
                $store => ['kind' => 'symlink', 'metadata' => ['revision' => $revision]],
                '/opt/orbit-runtime/current/vite-plus-home' => $directory(),
                '/opt/orbit-runtime/current/vite-plus-home/js_runtime/node' => $directory(['24.22.1']),
                '/opt/orbit-runtime/current/vite-plus-home/js_runtime/node/24.22.1/bin/node' => ['kind' => 'file'],
                default => throw new RuntimeException('Unexpected fixture read.'),
            };
        }

        return $answers;
    };
    $scope = new ReflectionMethod(RustInstanceCompleteServices::class, 'storeChanges');
    $graph = $scope->invoke(app(RustInstanceCompleteServices::class), $read, [],
        ['store' => ['type' => 'symlink'], 'runtime' => $directory()], 12);

    expect(array_keys($graph))->toBe(['store-stage', 'store-node', 'store-copy-24-22-1', 'store-stage-revision', 'store-publish', 'store-retire-stage'])
        ->and($graph['store-publish']['from_step'])->toBe('store-stage-revision')
        ->and($graph['store-publish']['input']['publication']['replacing'])->toBe($revision)
        ->and($graph['store-publish']['input']['publication']['gid'])->toBe(33)
        ->and($graph['store-publish']['input']['publication']['staged'])->toBe($store.'.complete-12')
        ->and($graph['store-retire-stage']['cleanup_after'])->toBe('store-stage');
});

it('binds a direct Node consumer to the Vite version read and refuses unknown pin sources', function (): void {
    $method = new ReflectionMethod(RustInstanceCompleteServices::class, 'nodeDemand');
    $unit = "WorkingDirectory=/srv/workspace\nExecStart=\"/opt/orbit-runtime/current/bin/node\" \"x.js\"\n";
    $absent = ['state' => 'absent'];
    $facts = ['node-pin' => ['type' => 'file'], 'nvm-pin' => $absent, 'manifest' => $absent, 'environment' => ['found' => false]];
    $services = app(RustInstanceCompleteServices::class);
    $graph = $method->invoke($services, fn () => $facts, [], '/srv/workspace', $unit);

    expect($graph['node-select']['expect'])->toBe(['source' => '.node-version'])
        ->and($graph['node-select']['capture'])->toBe('node_version')
        ->and($graph['node-install']['from_step'])->toBe('node-select')
        ->and($graph['node-install']['receipt_expect'])->toBe(['integer_changes' => true])
        ->and($method->invoke($services, fn () => [...$facts, 'node-pin' => $absent], [], '/srv/workspace', $unit))->toBeNull()
        ->and($method->invoke($services, fn () => [...$facts, 'manifest' => ['type' => 'file']], [], '/srv/workspace', $unit))->toBeNull()
        ->and($method->invoke($services, fn () => [...$facts, 'environment' => ['found' => true]], [], '/srv/workspace', $unit))->toBeNull();
});

it('revalidates the pre-observed Complete against the live handover binding', function (): void {
    $node = containerDefaultNode();
    $project = containerDefaultProject();
    $instance = Instance::query()->create(['name' => 'feature', 'project_id' => $project->id, 'node_id' => $node->id,
        'checkout_path' => '/srv/workspace', 'status' => InstanceState::SourceResolved]);
    $runtime = (new InstanceRuntime)->forceFill(['id' => 3, 'instance_id' => $instance->id, 'node_id' => $node->id,
        'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$instance->id, 'power_state' => InstanceRuntimePowerState::Running]);
    $create = (new Operation)->forceFill(['id' => 4, 'node_id' => $node->id, 'target_id' => $instance->id,
        'triggered_by' => 'node:1', 'status' => OperationStatus::Succeeded, 'state' => ['swamp_run_id' => 'engine-4']]);
    $provisioning = ['instance_id' => $instance->id, 'container' => ['processes' => []]];
    $input = ['direct_provisioning' => $provisioning];
    $services = app(RustInstanceCompleteServices::class);
    $observation = new PreparedCompleteServices(4, 3, $node->id, $instance->id, 'node:1', hrtime(true) / 1e9 + 5, $provisioning, []);
    $expired = new PreparedCompleteServices(4, 3, $node->id, $instance->id, 'node:1', hrtime(true) / 1e9 - 1, $provisioning, []);

    expect($services->stillAdmitted($instance, $runtime, $create, $input, 'node:1', $observation))->toBeTrue()
        ->and($services->stillAdmitted($instance, $runtime, $create, $input, 'node:2', $observation))->toBeFalse()
        ->and($services->stillAdmitted($instance, $runtime, $create, ['direct_provisioning' => []], 'node:1', $observation))->toBeFalse()
        ->and($services->stillAdmitted($instance, $runtime, $create, $input, 'node:1', $expired))->toBeFalse();
    $runtime->id = 5;
    expect($services->stillAdmitted($instance, $runtime, $create, $input, 'node:1', $observation))->toBeFalse();
});

it('renders ordered guest service inputs with the required manager and unit fields', function (): void {
    $at = ['instance' => ['project' => 'orbit-instances', 'name' => 'instance-12']];
    $git = ['at' => [...$at, 'user' => 'agent'], 'key' => 'user.name'];
    $unit = 'orbit-process-1-sleep.service';
    $digest = str_repeat('a', 64);
    $revision = ['device' => 1, 'inode' => 2, 'ctime_unix_seconds' => 1, 'ctime_nanoseconds' => 0];
    $workspace = ['workspace-0' => ['action' => 'file.ensure', 'input' => [
        'at' => $at, 'state' => 'metadata', 'path' => '/srv/workspace', 'from_revision' => $revision, 'mode' => '0775',
    ]]];
    $method = new ReflectionMethod(RustInstanceCompleteServices::class, 'steps');
    $graph = $method->invoke(app(RustInstanceCompleteServices::class), $at, $git, $unit, 1, 'unit bytes', 'helper bytes', $digest, $workspace);

    expect(array_keys($graph))->toBe(['node-helper', 'workspace-0', 'write-unit', 'reload-manager', 'start-unit', 'check-mark', 'check-git', 'check-unit'])
        ->and($graph['node-helper']['input']['owner'])->toBe(['uid' => 0, 'gid' => 0, 'mode' => '0755'])
        ->and($graph['workspace-0'])->toBe($workspace['workspace-0'])
        ->and($graph['write-unit']['input'])->toMatchArray(['state' => 'file', 'path' => '/etc/systemd/system/'.$unit,
            'content' => ['blob' => ['content' => 'unit bytes']], 'owner' => ['uid' => 0, 'gid' => 0, 'mode' => '0644']])
        ->and($graph['reload-manager'])->toBe(['action' => 'systemd.manager.ensure',
            'input' => ['at' => $at, 'reloaded' => true, 'force' => true, 'budget_ms' => 2000]])
        ->and($graph['start-unit']['input'])->toBe(['at' => $at, 'unit' => $unit, 'budget_ms' => 2000, 'strict' => true, 'enabled' => true, 'state' => 'running'])
        ->and($graph['check-mark']['expect'])->toBe(['sha256' => $digest])
        ->and($graph['check-git']['input'])->toBe($git)
        ->and($graph['check-unit']['input'])->toBe(['at' => $at, 'unit' => $unit, 'budget_ms' => 2000, 'diagnostics' => true])
        ->and($graph['check-unit']['expect'])->toBe(['active_state' => 'active'])
        ->and($graph['check-unit']['process_id'])->toBe(1);
});

/** @param array<string, mixed> $result */
function completionEnds(Operation $operation, string $status, array $result, ?string $code = null): Operation
{
    return app(InstanceCompleteProjection::class)->apply($operation, ['status' => $status, 'run_id' => 'complete-run', 'error_code' => $code,
        'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(), 'result' => ['instance_id' => $operation->target_id, ...$result]]);
}

/** An active routed clone needs its active Route first (`instances_active_route_update`). */
function completedClone(Instance $instance): void
{
    Route::query()->whereHas('targets', fn ($query) => $query->where('instance_id', $instance->id))->update(['status' => 'active']);
    $instance->update(['status' => InstanceState::Active, 'first_setup_pending' => false]);
}

function completionRefusal(Instance $instance): string
{
    try {
        app(StartInstanceCompleteAction::class)->execute($instance);
    } catch (ResourceOperationException $exception) {
        return $exception->errorCode;
    }

    return 'admitted';
}

/** A vault socket that answers every put and records each key and value. */
function completionVault(): object
{
    return new class implements WebSocketClient
    {
        /** @var list<array{type: string, key: string, value: string}> */
        public array $puts = [];

        /** @var list<array<string, mixed>> */
        private array $frames = [];

        private bool $open = false;

        public function connect(WebSocketEndpoint $endpoint, float $timeoutSeconds): void
        {
            $this->open = true;
        }

        public function send(array $message): void
        {
            $this->frames[] = $message;
        }

        public function receive(float $timeoutSeconds): array
        {
            $frame = end($this->frames);
            $this->puts[] = ['type' => $frame['type'], 'key' => $frame['payload']['key'], 'value' => (string) ($frame['payload']['value'] ?? '')];

            return [['id' => $frame['id'], 'type' => $frame['type'], 'payload' => ['data' => [
                'vaultName' => $frame['payload']['vaultName'], 'secretKey' => $frame['payload']['key'], 'vaultType' => 'local_encryption']]]];
        }

        public function close(): void
        {
            $this->open = false;
        }

        public function isConnected(): bool
        {
            return $this->open;
        }
    };
}

describe('admission', function (): void {
    it('admits a registered source_resolved clone with the Instance lock, its Processes and a Route capture', function (): void {
        [$instance, $create] = clonePendingCompletion();

        $operation = app(StartInstanceCompleteAction::class)->execute($instance);

        expect($operation->kind)->toBe('instance.complete')
            ->and($operation->lock_key)->toBe(OperationStore::lockKey('instance', $instance->id))
            ->and($operation->input['create_operation_id'])->toBe($create->id)
            ->and($operation->input['route_id'])->toBe($create->input['route_id'])
            ->and($operation->input)->toHaveKeys(['route_create', 'route_lifecycle', 'execution_secrets'])
            ->and($operation->input['direct_provisioning']['container']['clone'])->toBe($create->input['direct_provisioning']['container']['clone'])
            ->and(RoutePublicationHolds::nodes($operation))->not->toBe([]);
    });

    it('refuses an active clone, a default, a clone with no registered T3 server, and a held Instance lock', function (): void {
        [$instance] = clonePendingCompletion();
        completedClone($instance);
        expect(completionRefusal($instance))->toBe('instance.complete_unavailable');
        $instance->update(['status' => InstanceState::SourceResolved]);
        Route::query()->whereHas('targets', fn ($query) => $query->where('instance_id', $instance->id))->update(['status' => 'pending']);

        $default = Instance::query()->where('project_id', $instance->project_id)->where('name', 'default')->firstOrFail();
        expect(completionRefusal($default))->toBe('instance.complete_unavailable');

        ConnEnvironment::query()->where('instance_id', $instance->id)->delete();
        expect(completionRefusal($instance))->toBe('instance.complete_unavailable');

        ConnEnvironment::query()->forceCreate(['environment_id' => 'env-again', 'label' => 'x', 'url' => 'http://10.44.0.7:3800',
            'node_id' => $instance->node_id, 'instance_id' => $instance->id, 'admin_session' => 's', 'admin_session_expires_at' => now()->addDay(), 'registered_at' => now()]);
        $holder = Operation::query()->create(['kind' => 'instance.deploy', 'target_type' => 'instance', 'target_id' => $instance->id, 'node_id' => $instance->node_id,
            'lock_key' => OperationStore::lockKey('instance', $instance->id), 'input' => [], 'state' => [], 'status' => OperationStatus::Running, 'sequence' => 1, 'attempts' => 0]);
        expect(completionRefusal($instance))->toBe('operation.target_busy');
        $holder->forceFill(['status' => OperationStatus::Succeeded, 'lock_key' => null])->save();
        expect(completionRefusal($instance))->toBe('admitted');
    });

    it('refuses a retained failed create today: its T3 server is recorded only by a successful create', function (): void {
        [$instance] = clonePendingCompletion(registered: false);

        expect($instance->status)->toBe(InstanceState::SourceResolved)
            ->and($instance->starting_commit)->not->toBeNull()
            ->and(completionRefusal($instance))->toBe('instance.complete_unavailable');
    });

    it('answers 409 instance.complete_unavailable over the API for an active clone and starts nothing', function (): void {
        [$instance] = clonePendingCompletion();
        completedClone($instance);
        $caller = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'reader', 'status' => 'active',
            'platform' => 'linux', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit']));
        $caller->accessibleNodes()->attach($instance->node_id);
        $before = Operation::query()->count();

        $this->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])->postJson('/api/v1/instances/'.$instance->id.'/complete')
            ->assertStatus(409)->assertJsonPath('error.code', 'instance.complete_unavailable');

        expect(Operation::query()->count())->toBe($before);
    });
});

describe('the run input', function (): void {
    it('frames the release scripts beside the Process files in its one single-line copy, and names the Route it publishes', function (): void {
        [$instance] = clonePendingCompletion();
        // The copy is framed at the run's start from the admitted input alone: a completion admitted by the release before starts with it.
        $operation = runningCompletion($instance);

        $run = app(InstanceCompleteProjection::class)->input($operation);

        $swamp = base_path('../../swamp');
        $put = collect($this->completionVault->puts)->firstWhere('key', 'instance-complete-processes-'.$operation->id);
        $value = json_decode($put['value'], true, flags: JSON_THROW_ON_ERROR);
        // Swamp turns a vault value with a newline into one regular expression, which a 32 KB line breaks (release 2080): one line.
        expect($put['value'])->not->toContain("\n")
            ->and(strlen($put['value']))->toBeLessThan(CloneStage::MaxBytes)
            // The same key as before: the grants and the workflow's input pattern stay.
            ->and($run['execution_secrets']['process_environments'])->toBe(['vault' => 'orbit-control-inputs', 'key' => 'instance-complete-processes-'.$operation->id])
            ->and(array_keys($value))->toBe(['stage', 'private', 'processes'])
            // The services part reads `private`; a workflow that stages from its input step reads the top-level `processes`.
            ->and(json_decode($value['private'], true))->toBe(['processes' => $value['processes']])
            ->and($value['stage'])->toBe(new CloneStage()->payload($run['intent']['container'], $run['intent']['ssh_execution']['target']['user']))
            ->and($value['stage']['container'])->toBe($run['intent']['container'])
            ->and($value['stage']['script'])->toBe(file_get_contents($swamp.'/scripts/instance_clone.py'))
            ->and($run['intent']['clone_launcher'])->toBe(file_get_contents($swamp.'/scripts/instance_clone_launch.py'))
            ->and($value['stage']['launcher'])->toBe($run['intent']['clone_launcher'])
            ->and($run['intent']['route'])->toBe($operation->input['route_create'])
            ->and($run['intent']['route_mutations'])->toHaveKeys(['artifacts', 'restore'])
            ->and($run['intent'])->toHaveKeys(['database', 'server_database', 'server_valkey', 'container', 'ssh_execution'])
            ->and($run['intent'])->not->toHaveKey('fleet');
    });
});

it('refuses a completion copy over its cap by name, and never writes a copy with a newline', function (): void {
    $payload = new CloneStage()->payload(['instance_id' => 7], 'orbit');
    $processes = (object) ['/etc/orbit/processes/1/a.env' => "QUEUE=one\nSECOND=two\n"];

    expect(CloneStage::completion($payload, $processes))->not->toContain("\n")
        ->and(json_decode(json_decode(CloneStage::completion($payload, $processes), true)['private'], true)['processes'])->toBe((array) $processes)
        ->and(fn () => CloneStage::completion([...$payload, 'script' => str_repeat('x', CloneStage::MaxBytes)], $processes))
        ->toThrow(ResourceOperationException::class, 'more than the 1048576 a completion may send');
    try {
        CloneStage::completion([...$payload, 'script' => str_repeat('x', CloneStage::MaxBytes)], $processes);
    } catch (ResourceOperationException $refused) {
        expect([$refused->errorCode, $refused->status])->toBe(['instance.complete_launch_too_large', 409]);
    }
});

describe('the terminal projection', function (): void {
    it('makes the Route and then the clone active on success', function (): void {
        [$instance] = clonePendingCompletion();
        $operation = runningCompletion($instance);

        completionEnds($operation, 'succeeded', ['ready' => true]);

        $instance->refresh();
        expect($instance->status)->toBe(InstanceState::Active)
            ->and($instance->provisioning_step)->toBe('active')
            ->and($instance->first_setup_pending)->toBeFalse()
            ->and(Route::query()->findOrFail($operation->input['route_id'])->status->value)->toBe('active')
            ->and($operation->refresh()->status)->toBe(OperationStatus::Succeeded)
            ->and($operation->lock_key)->toBeNull();
    });

    it('keeps the clone, its running container and its T3 registration after a failure, and names instance:complete as the retry', function (): void {
        [$instance] = clonePendingCompletion();
        $operation = runningCompletion($instance);
        $failure = ['process_id' => 41, 'unit' => 'orbit-process-41-worker.service', 'state' => 'failed'];

        completionEnds($operation, 'failed', ['ready' => false, 'failed_step' => 'check', 'error_code' => 'instance.container_process_inactive',
            'process_failure' => $failure], 'instance.container_process_inactive');

        $instance->refresh();
        $result = $operation->refresh()->result;
        expect($instance->status)->toBe(InstanceState::SourceResolved)
            ->and($instance->failed_step)->toBe('check')
            ->and($instance->error_code)->toBe('instance.container_process_inactive')
            ->and($instance->starting_commit)->toBe(str_repeat('a', 40))
            ->and(InstanceRuntime::query()->where('instance_id', $instance->id)->firstOrFail()->power_state)->toBe(InstanceRuntimePowerState::Running)
            ->and(ConnEnvironment::query()->where('instance_id', $instance->id)->exists())->toBeTrue()
            ->and($result['process_failure'])->toBe($failure)
            ->and($result['recovery']['state'])->toBe('retained_for_retry')
            ->and($result['recovery']['retry'])->toBe(['command' => 'instance:complete', 'instance_id' => $instance->id, 'new_idempotency_key' => true])
            ->and($result['recovery']['destroy']['command'])->toBe('instance:destroy');
        // The retry is the same admission again.
        expect(completionRefusal($instance))->toBe('admitted');
    });

    it('records why the fleet did not start as the failure detail, redacted, and changes no other failure', function (): void {
        [$instance] = clonePendingCompletion();
        $native = ['failed_step' => 'clone-fleet', 'detail' => 'Command exited with code 2', 'stderr_recorded' => false];
        $runs = [['failed_step' => 'fleet', 'error_code' => 'instance.container_fleet_resume_failed',
            'detail' => "Check Doctor: Readiness check 'doctor' failed after 300 s: HTTP 200: {} password=hunter2-secret-value"],
            ['failed_step' => 'workspace', 'error_code' => 'instance.create_workspace_failed']];
        $ended = [];
        foreach ($runs as $result) {
            $operation = runningCompletion($instance->refresh());
            $ended[] = app(InstanceCompleteProjection::class)->apply($operation, ['status' => 'failed', 'run_id' => 'complete-run', 'error_code' => $result['error_code'],
                'failure' => [...$native, 'failed_step' => $result['failed_step'] === 'fleet' ? 'clone-fleet' : 'clone-services'],
                'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
                'result' => ['ready' => false, 'instance_id' => $instance->id, ...$result]]);
        }
        [$fleet, $other] = $ended;
        $failure = $fleet->refresh()->state['native_failure'];
        expect($fleet->error_code)->toBe('instance.container_fleet_resume_failed')
            ->and($fleet->result)->not->toHaveKey('detail')
            ->and([$failure['failed_step'], $failure['stderr_recorded']])->toBe(['clone-fleet', true])
            ->and($failure['detail'])->toStartWith("Check Doctor: Readiness check 'doctor' failed after 300 s")
            ->and($failure['detail'])->not->toContain('hunter2-secret-value')
            // Any other failed completion keeps the native step's failure as it was.
            ->and($other->refresh()->state['native_failure'])->toBe([...$native, 'failed_step' => 'clone-services']);
    });

    it('asks for a definition change after a dead Project Process, and the retry installs the definitions as they are now', function (): void {
        [$instance] = clonePendingCompletion();
        $definition = ProcessDefinition::query()->create(['project_id' => $instance->project_id, 'name' => 'worker', 'environments' => ['development'],
            'spec' => ['runtime' => 'systemd', 'command' => ['/bin/false']]]);
        $operation = runningCompletion($instance);
        $process = Process::query()->where('owner_id', $instance->id)->where('source_definition_id', $definition->id)->sole();
        expect(array_column($operation->input['direct_provisioning']['container']['processes'], 'id'))->toContain($process->id);
        $dead = ['ready' => false, 'failed_step' => 'check', 'error_code' => 'instance.container_process_inactive'];

        completionEnds($operation, 'failed', [...$dead, 'process_failure' => ['process_id' => $process->id, 'unit' => 'u', 'state' => 'failed']], 'instance.container_process_inactive');
        expect($operation->refresh()->result['recovery']['retry']['requires'] ?? null)->toBe('project_process_definition');
        // A failure the activity log and the alert webhook report, as for a failed create.
        expect(Activity::query()->where('description', 'instance.operation_failed')->get()->pluck('properties.kind')->all())->toContain('instance.complete');

        $definition->update(['spec' => ['runtime' => 'systemd', 'command' => ['/bin/sleep', '3600']]]);
        $retry = runningCompletion($instance->refresh());
        expect($process->refresh()->runtime_config['command'][0])->toBe('/bin/sleep');
        // A built-in unit's failure keeps the plain retry.
        completionEnds($retry, 'failed', [...$dead, 'process_failure' => ['process_id' => $process->id + 1000, 'unit' => 'orbit-frankenphp.service', 'state' => 'failed']],
            'instance.container_process_inactive');
        expect($retry->refresh()->result['recovery']['retry'])->not->toHaveKey('requires');
    });

    it('keeps, in the first completion, the Processes its create admitted: a definition edited before the hand-over is not installed', function (): void {
        $node = containerDefaultNode();
        $node->update(['tld' => 'beast.test']);
        $project = containerDefaultProject(ProjectType::LaravelApp, '8.5');
        $definition = ProcessDefinition::query()->create(['project_id' => $project->id, 'name' => 'worker', 'environments' => ['development'],
            'spec' => ['runtime' => 'systemd', 'command' => ['/bin/false']]]);
        $seed = containerCreate($project, $node);
        $seed->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => 'seed-run']])->save();
        app(DevelopmentInstanceCreateProjection::class)->apply($seed, ['status' => 'succeeded', 'run_id' => 'seed-run', 'started_at' => now()->toIso8601String(),
            'finished_at' => now()->toIso8601String(), 'result' => ['instance_id' => $seed->target_id, 'ready' => true, 'commit' => str_repeat('c', 40)]]);
        $create = containerCreate($project, $node, 'feature');
        $create->forceFill(['status' => 'running', 'state' => ['swamp_run_id' => 'run-1']])->save();
        $process = Process::query()->where('owner_id', $create->target_id)->where('source_definition_id', $definition->id)->sole();
        // The definition changes while the create runs.
        $definition->update(['spec' => ['runtime' => 'systemd', 'command' => ['/bin/sleep', '3600']]]);
        swampVaultStandIn();
        workspaceReader();

        app(DevelopmentInstanceCreateProjection::class)->apply($create->refresh(), ['status' => 'succeeded', 'run_id' => 'run-1',
            'started_at' => now()->toIso8601String(), 'finished_at' => now()->toIso8601String(),
            'result' => ['ready' => true, 'instance_id' => $create->target_id, 'commit' => str_repeat('c', 40), 't3' => [
                'environment_id' => 'env-feature', 'server_version' => '0.1.7', 'expires_at' => '2026-12-10T10:00:00.000Z',
                'gateway_session' => ['vault' => 'orbit-control-inputs', 'key' => 'nckrtl-instance-t3-model-register-session-gateway-1-token'],
                'swamp_session' => ['vault' => 'orbit-control-inputs', 'key' => 'nckrtl-instance-t3-model-register-session-swamp-1-token']]]]);

        $first = Operation::query()->findOrFail($create->refresh()->result['completion_operation_id']);
        $unit = collect($first->input['direct_provisioning']['container']['processes'])->firstWhere('id', $process->id);
        expect($process->refresh()->runtime_config['command'][0])->toBe('/bin/false')
            ->and($unit['content'])->toContain('/bin/false')->not->toContain('/bin/sleep');
    });

    it('marks the Route of a failed publication, and keeps the clone after a cancel', function (): void {
        [$instance] = clonePendingCompletion();
        $operation = runningCompletion($instance);
        completionEnds($operation, 'failed', ['ready' => false, 'failed_step' => 'route', 'error_code' => 'instance.create_route_failed'], 'instance.create_route_failed');
        expect(Route::query()->findOrFail($operation->input['route_id'])->only(['failed_step', 'error_code']))
            ->toBe(['failed_step' => 'native-create', 'error_code' => 'instance.create_route_failed']);

        $cancelled = runningCompletion($instance->refresh());
        completionEnds($cancelled, 'cancelled', ['ready' => false]);
        $instance->refresh();
        expect($cancelled->refresh()->status)->toBe(OperationStatus::Cancelled)
            ->and($instance->status)->toBe(InstanceState::SourceResolved)
            ->and($instance->error_code)->toBe('operation.cancelled')
            ->and($cancelled->result['recovery']['retry']['command'])->toBe('instance:complete')
            ->and(InstanceRuntime::query()->where('instance_id', $instance->id)->firstOrFail()->power_state)->toBe(InstanceRuntimePowerState::Running);
    });
});

it('holds the Route Nodes, blocks a Gateway release and has its own fixed budget', function (): void {
    expect(RoutePublicationHolds::applies('instance.complete'))->toBeTrue()
        ->and(RoutePublicationHolds::applies('instance.create'))->toBeTrue()
        ->and(WaitForGatewayReleaseIdleAction::BlockingKindPatterns)->toContain('instance.complete')
        ->and(OperationBudgetTable::SecondsByKind['instance.complete'])->toBe(1800);
});

it('keeps the clone for a retry when the completion is cancelled before its run starts', function (): void {
    [$instance] = clonePendingCompletion();
    $operation = app(StartInstanceCompleteAction::class)->execute($instance);

    app(CancelOperationAction::class)->execute($operation);

    $operation->refresh();
    $instance->refresh();
    expect($operation->status)->toBe(OperationStatus::Cancelled)
        ->and($operation->lock_key)->toBeNull()
        ->and($operation->result['recovery']['retry']['command'])->toBe('instance:complete')
        ->and($instance->status)->toBe(InstanceState::SourceResolved)
        ->and([$instance->failed_step, $instance->error_code])->toBe(['complete', 'operation.cancelled'])
        ->and(completionRefusal($instance))->toBe('admitted');
});

/** Bind the same synthetic identity as R5 admission for focused lifecycle tests. */
function bindR5(Instance $instance): Operation
{
    $operation = app(StartInstanceCompleteAction::class)->execute($instance, 'node:'.$instance->node_id);
    $operation->forceFill(['state' => [...($operation->state ?? []), 'swamp_run_id' => 'engine-'.$operation->id,
        'engine' => ['owner' => 'rust', 'instance_plan' => RustInstanceAdmission::CompletePlan, 'start_pending' => true]]])->save();

    return $operation;
}

it('uses stock pre-run cancellation for an unclaimed R5 operation', function (): void {
    [$instance] = clonePendingCompletion();
    $operation = bindR5($instance);
    $this->mock(MachineBus::class)->shouldNotReceive('nudge');

    $cancelled = app(CancelOperationAction::class)->execute($operation);

    expect($cancelled->status)->toBe(OperationStatus::Cancelled)
        ->and($cancelled->lock_key)->toBeNull()
        ->and($cancelled->error_code)->toBeNull()
        ->and($cancelled->result['recovery']['retry']['instance_id'])->toBe($instance->id)
        ->and($instance->refresh()->status)->toBe(InstanceState::SourceResolved);
});

it('expires an unclaimed R5 admission and releases its hold on verified non-start', function (): void {
    [$instance] = clonePendingCompletion();
    $operation = bindR5($instance);
    $operation->forceFill(['created_at' => now()->subSeconds(601)])->save();
    $this->mock(MachineBus::class)->shouldNotReceive('nudge');

    $expiry = app(ExpireOperationAction::class);
    expect(OperationRunBudgets::seconds($operation))->toBe(600);
    $expiry->execute($operation);
    $expiry->releaseUnclaimedComplete($operation->id);

    $operation->refresh();
    expect($operation->error_code)->toBe('operation.timed_out')
        ->and($operation->state['native_timeout']['budget_seconds'])->toBe(600)
        ->and($operation->state['native_timeout']['no_run_verified_at'])->toBeString()
        ->and($operation->state)->not->toHaveKey('overdue_since')
        ->and($operation->lock_key)->toBeNull()
        ->and($instance->refresh()->status)->toBe(InstanceState::SourceResolved);
});

it('recovers a recorded R5 outcome without step rows and projects a late cancel', function (): void {
    [$instance] = clonePendingCompletion();
    $operation = bindR5($instance);
    $state = $operation->state;
    $at = Engine::nowMs();
    $state['engine'] = [...$state['engine'], 'start_pending' => false, 'started_ms' => $at, 'finished_ms' => $at,
        'instance_outcome' => ['status' => 'succeeded', 'result' => ['instance_id' => $instance->id, 'ready' => true]]];
    $operation->forceFill(['status' => OperationStatus::Running, 'started_at' => now(), 'cancel_requested_at' => now(),
        'state' => $state])->save();
    $this->mock(MachineBus::class)->shouldReceive('nudge')->once()->with($operation->id, Mockery::pattern('/^nudge-/'));

    $engine = app(Engine::class);
    $engine->nudgeIfStalled($operation);
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);

    $operation->refresh();
    expect($operation->status)->toBe(OperationStatus::Cancelled)
        ->and($operation->result['ready'])->toBeFalse()
        ->and($operation->result['recovery']['retry']['instance_id'])->toBe($instance->id)
        ->and($operation->lock_key)->toBeNull();
});

it('schedules a PHP projection retry before acknowledging a recorded R5 outcome that fails validation', function (): void {
    [$instance] = clonePendingCompletion();
    $operation = bindR5($instance);
    $this->freezeTime();
    $at = Engine::nowMs();
    $state = $operation->state;
    $state['engine'] = [...$state['engine'], 'start_pending' => false, 'started_ms' => $at, 'finished_ms' => $at,
        'instance_outcome' => ['status' => 'succeeded', 'result' => ['instance_id' => $instance->id, 'ready' => false]]];
    $operation->forceFill(['status' => OperationStatus::Running, 'started_at' => now(), 'state' => $state])->save();
    $bus = $this->mock(MachineBus::class);
    $bus->shouldReceive('scheduleDeadline')->once()->with($operation->id, 'projection', 1, $at + 2000);
    $bus->shouldReceive('scheduleDeadline')->once()->with($operation->id, 'projection', 2, $at + 6000);

    $event = fn () => app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    $event();
    $event();
    expect($operation->refresh()->state['engine']['finish_attempts'])->toBe(1)
        ->and($operation->lock_key)->toBe('instance:'.$instance->id);
    $this->travel(2)->seconds();
    $event();
    $this->travel(4)->seconds();
    $event();

    expect($operation->refresh()->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('engine.projection_failed')
        ->and($operation->lock_key)->toBeNull()
        ->and($instance->refresh()->status)->toBe(InstanceState::SourceResolved);
});

it('deletes the completion\'s own vault copy and every copy its input names when the clone is destroyed', function (): void {
    [$instance] = clonePendingCompletion();
    $operation = runningCompletion($instance);
    app(InstanceCompleteProjection::class)->input($operation);
    $routeKeys = collect($operation->input['execution_secrets'])->pluck('key')->all();
    $destroy = Operation::query()->create(['kind' => 'instance.destroy', 'target_type' => 'instance', 'target_id' => $instance->id,
        'node_id' => $instance->node_id, 'input' => [], 'state' => [], 'status' => OperationStatus::Succeeded, 'sequence' => 1, 'attempts' => 0]);

    app(ContainerDestroyExecutionCopies::class)->remove($destroy);

    $deleted = collect($this->completionVault->puts)->where('type', 'vault.delete')->pluck('key')->all();
    expect($deleted)->toContain('instance-complete-processes-'.$operation->id, ...$routeKeys);
});

it('counts a clone as registered from its Conn row, also while Conn is off', function (): void {
    [$instance] = clonePendingCompletion();
    app(ExtensionStore::class)->set('conn', false);

    expect(app(InstanceLifecycleContributions::class)->registered($instance))->toBeTrue();
    ConnEnvironment::query()->where('instance_id', $instance->id)->delete();
    expect(app(InstanceLifecycleContributions::class)->registered($instance))->toBeFalse();
});

describe('Conn\'s Retry', function (): void {
    it('admits the completion over the core endpoint for a device, replays its key, and refuses what the core admission refuses', function (): void {
        [$instance] = clonePendingCompletion();
        $phone = Node::withoutEvents(fn (): Node => Node::query()->create(['name' => 'phone', 'status' => 'active',
            'platform' => 'linux', 'wireguard_ip' => '10.44.0.77', 'public_ssh_host' => '10.44.0.77', 'user' => 'orbit']));
        $phone->accessibleNodes()->attach($instance->node_id);
        $call = fn (string $key, array $body = []) => $this->withServerVariables(['REMOTE_ADDR' => $phone->wireguard_ip])
            ->postJson('/api/v1/instances/'.$instance->id.'/complete', $body, ['Idempotency-Key' => $key]);

        $first = $call('retry-1')->assertAccepted()->assertJsonPath('data.kind', 'instance.complete')->assertJsonPath('data.target_id', $instance->id);
        $call('retry-1')->assertAccepted()->assertJsonPath('data.id', $first->json('data.id'));
        $call('retry-2')->assertConflict()->assertJsonPath('error.code', 'operation.target_busy');
        $call('retry-3', ['force' => true])->assertStatus(422)->assertJsonPath('error.code', 'validation.failed');
        $this->withServerVariables(['REMOTE_ADDR' => $phone->wireguard_ip])->postJson('/api/v1/instances/'.$instance->id.'/complete', ['force' => true])
            ->assertStatus(422)->assertJsonPath('error.code', 'validation.failed');
        expect(Operation::query()->where('kind', 'instance.complete')->count())->toBe(1)
            ->and(Operation::query()->findOrFail($first->json('data.id'))->triggered_by)->toBe('node:'.$phone->id);

        Operation::query()->whereKey($first->json('data.id'))->update(['status' => 'failed', 'lock_key' => null, 'finished_at' => now()]);
        completedClone($instance);
        $call('retry-4')->assertConflict()->assertJsonPath('error.code', 'instance.complete_unavailable');
    });

    it('replays a pre-upgrade completion receipt at its core address', function (bool $conn): void {
        [$instance] = clonePendingCompletion();
        $caller = $instance->node;
        $caller->accessibleNodes()->attach($caller->id);
        $operation = app(StartInstanceCompleteAction::class)->execute($instance, 'node:'.$caller->id);
        $legacy = $conn
            ? ['caller_node_id' => $caller->id, 'command' => 'conn:instance:complete', 'target' => ['instance_id' => (string) $instance->id]]
            : ['target' => ['instance' => $instance->id]];
        $operation->forceFill(['idempotency_key' => 'pre-upgrade', 'idempotency_fingerprint' => hash('sha256', json_encode(
            [...$legacy, 'input' => '{}'], JSON_THROW_ON_ERROR))])->save();

        $path = '/api/v1/instances/'.$instance->id.'/complete';
        $request = fn (string $body) => $this->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])->call('POST', $path,
            server: ['HTTP_IDEMPOTENCY_KEY' => 'pre-upgrade', 'CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json'], content: $body);
        $request('{"force":true}')->assertConflict()->assertJsonPath('error.code', 'operation.idempotency_conflict');
        $other = containerDefaultNode('other-device', '10.44.0.43', false);
        $other->accessibleNodes()->attach($instance->node_id);
        $this->withServerVariables(['REMOTE_ADDR' => $other->wireguard_ip])->call('POST', $path,
            server: ['HTTP_IDEMPOTENCY_KEY' => 'pre-upgrade', 'CONTENT_TYPE' => 'application/json', 'HTTP_ACCEPT' => 'application/json'], content: '{}')
            ->assertConflict()->assertJsonPath('error.code', 'operation.idempotency_conflict');
        $request('{}')->assertAccepted()->assertJsonPath('data.id', $operation->id);
        expect(Operation::query()->where('kind', 'instance.complete')->count())->toBe(1);
    })->with(['old core' => false, 'old Conn' => true]);

    it('binds a key to its caller and refuses a Node with no access to the clone\'s Node', function (): void {
        [$instance] = clonePendingCompletion();
        $node = fn (string $name, string $ip): Node => Node::withoutEvents(fn (): Node => Node::query()->create(['name' => $name, 'status' => 'active',
            'platform' => 'linux', 'wireguard_ip' => $ip, 'public_ssh_host' => $ip, 'user' => 'orbit']));
        $phone = $node('phone', '10.44.0.77');
        $phone->accessibleNodes()->attach($instance->node_id);
        $tablet = $node('tablet', '10.44.0.78');
        $tablet->accessibleNodes()->attach($instance->node_id);
        $stranger = $node('stranger', '10.44.0.79');
        $call = fn (Node $caller, string $key) => $this->withServerVariables(['REMOTE_ADDR' => $caller->wireguard_ip])
            ->postJson('/api/v1/instances/'.$instance->id.'/complete', [], ['Idempotency-Key' => $key]);

        $call($phone, 'shared-key')->assertAccepted();
        $call($tablet, 'shared-key')->assertStatus(409)->assertJsonPath('error.code', 'operation.idempotency_conflict');
        $call($stranger, 'stranger-key')->assertForbidden()->assertJsonPath('error.code', 'node_access.required');
        expect(Operation::query()->where('kind', 'instance.complete')->count())->toBe(1);
    });
});
