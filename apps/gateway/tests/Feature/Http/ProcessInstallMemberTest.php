<?php

declare(strict_types=1);

use App\Data\Instances\InstanceData;
use App\Domain\Engine\Engine;
use App\Domain\Instances\InstanceRegisterResult;
use App\Domain\Operations\DirectOperation;
use App\Domain\Processes\RustProcessInstallMember;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Models\Project;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\DB;

uses(LazilyRefreshDatabase::class);

it('restricts a signed member callback to the bound registration, Process and Swamp peer', function (): void {
    $swamp = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'swamp', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
        'wireguard_ip' => '10.44.0.6', 'public_ssh_host' => '10.44.0.6',
    ]));
    $swamp->roles()->create(['role' => 'swamp', 'status' => 'active']);
    $node = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'dev', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
        'wireguard_ip' => '10.44.0.7', 'public_ssh_host' => '10.44.0.7',
    ]));
    $run = '39cbd56b-92ee-456d-a63a-98172afeee90';
    $operation = Operation::query()->create([
        'kind' => 'instance.register', 'target_type' => 'instance', 'target_id' => 1,
        'node_id' => $node->id, 'status' => 'running', 'lock_key' => 'process:10',
        'input' => ['rust_process_member' => 10],
        'state' => ['swamp_run_id' => $run, 'engine' => ['owner' => 'rust', 'receipt_plan' => [
            'kind' => 'instance.register', 'native_run' => $run, 'fence' => 'process:10',
        ]]],
    ]);
    $path = '/api/v1/direct-operations/'.$operation->id.'/process-install-member';
    $input = ['run_id' => $run, 'process_id' => 10];

    expect(app(DirectOperation::class)->workflowFor($operation))->toBe(RustProcessInstallMember::Workflow)
        ->and(Engine::owns($operation))->toBeFalse()
        ->and(Engine::requiresReceipt($operation))->toBeTrue();
    $this->withServerVariables(['REMOTE_ADDR' => $node->wireguard_ip])->postJson($path, $input)->assertForbidden();
    $this->withServerVariables(['REMOTE_ADDR' => $swamp->wireguard_ip])
        ->postJson($path, [...$input, 'process_id' => 11])->assertForbidden();
    $this->postJson($path, [...$input, 'run_id' => '52dcc65e-a097-48ac-8863-38b1ae0914c8'])->assertConflict();
    $this->postJson($path, $input)->assertOk()->assertJsonPath('data.status', 'pending');
    $state = $operation->state;
    $state['engine']['finished_ms'] = 1_000;
    $state['engine']['receipt_outcome'] = ['status' => 'succeeded'];
    $operation->update(['state' => $state]);
    $this->postJson($path, $input)->assertOk()->assertJsonPath('data.status', 'succeeded');
    expect($operation->fresh()->status->value)->toBe('running')
        ->and(Engine::requiresReceipt($operation->refresh()))->toBeFalse();
    $this->assertDatabaseCount('operations', 1);
});

it('settles the indexed Process with its native registration after both results succeed', function (bool $rustBroadcast): void {
    config(['orbit.rust_direct_broadcast' => $rustBroadcast]);
    $node = Node::withoutEvents(fn () => Node::query()->create([
        'name' => 'dev', 'status' => 'active', 'platform' => 'linux', 'user' => 'orbit',
        'wireguard_ip' => '10.44.0.7', 'public_ssh_host' => '10.44.0.7',
    ]));
    $project = Project::query()->create([
        'name' => 'tool', 'slug' => 'tool', 'type' => 'node-package', 'repository_url' => 'https://github.com/example/tool.git',
        'default_branch' => 'main', 'root' => '.', 'is_laravel' => false,
    ]);
    $instance = Instance::query()->create([
        'project_id' => $project->id, 'node_id' => $node->id, 'name' => 'default', 'checkout_path' => '/home/orbit/apps/tool/default',
        'branch' => 'main', 'status' => 'reserved', 'first_setup_pending' => true, 'source_is_laravel' => false,
    ]);
    $process = Process::query()->create([
        'owner_type' => 'instance', 'owner_id' => $instance->id, 'name' => 'worker', 'runtime' => 'systemd',
        'runtime_config' => ['command' => ['/bin/sleep', 'infinity']], 'restart_policy' => 'always',
        'desired_state' => 'running', 'status' => 'provisioning',
    ]);
    $run = '52dcc65e-a097-48ac-8863-38b1ae0914c8';
    $hash = hash('sha256', 'frozen template');
    $operation = Operation::query()->create([
        'kind' => 'instance.register', 'target_type' => 'instance', 'target_id' => $instance->id,
        'node_id' => $node->id, 'status' => 'running', 'lock_key' => 'process:'.$process->id,
        'input' => ['rust_process_member' => $process->id, 'route_id' => null, 'protect_environment' => false,
            'setup' => ['steps' => []], 'members' => [['id' => $process->id, 'input' => [
                'process_id' => $process->id, 'desired' => 'running', 'content_hash' => $hash,
            ]]], 'facts' => [
                'registered' => true, 'branch' => 'main', 'commit' => str_repeat('a', 40), 'detached' => false, 'digest' => null,
                'common' => $instance->checkout_path.'/.git', 'default_branch' => 'main', 'inferred_slug' => 'tool', 'php_version' => null, 'laravel' => false,
            ]],
        'state' => ['swamp_run_id' => $run, 'engine' => ['owner' => 'rust', 'receipt_plan' => ['kind' => 'instance.register', 'native_run' => $run]]],
    ]);
    $projection = app(InstanceRegisterResult::class);
    $terminal = [
        'run_id' => $run, 'status' => 'succeeded', 'started_at' => now()->toISOString(), 'finished_at' => now()->toISOString(),
        'result' => ['steps' => ['Create, start Processes-0' => ['status' => 'succeeded']]],
    ];

    expect(fn () => $projection->apply($operation, $terminal))->toThrow(ResourceOperationException::class);
    $state = $operation->state;
    $state['engine']['finished_ms'] = 1_000;
    $state['engine']['receipt_outcome'] = ['status' => 'succeeded'];
    $operation->update(['state' => $state]);
    if ($rustBroadcast) {
        DB::beginTransaction();
        $projection->apply($operation, $terminal);
        expect(DB::table('rust_broadcast_outbox')->where('channel', 'orbit')->orderBy('id')->pluck('event')->all())
            ->toBe(['operation.updated', 'instance.updated']);
        $this->assertDatabaseCount('rust_broadcast_outbox', 3);
        DB::rollBack();
        $this->assertDatabaseCount('rust_broadcast_outbox', 0);
        expect($operation->fresh()->status->value)->toBe('running')
            ->and($instance->fresh()->status->value)->toBe('reserved');
    }
    $projection->apply($operation, $terminal);

    expect($operation->fresh()->status->value)->toBe('succeeded')
        ->and($operation->fresh()->lock_key)->toBeNull()
        ->and($instance->fresh()->status->value)->toBe('active')
        ->and($instance->fresh()->first_setup_pending)->toBeFalse()
        ->and($process->fresh()->status->value)->toBe('active')
        ->and($process->fresh()->systemd_activation_hash)->toBe($hash);
    $projection->apply($operation, $terminal);
    $this->assertDatabaseCount('operations', 1);
    $outbox = DB::table('rust_broadcast_outbox')->where('event', 'instance.updated');
    if ($rustBroadcast) {
        $snapshot = $outbox->sole();
        expect($snapshot->channel)->toBe('orbit')
            ->and(json_decode($snapshot->snapshot, true, flags: JSON_THROW_ON_ERROR))
            ->toBe(InstanceData::fromModel($instance->refresh())->toArray());
    } else {
        expect($outbox->exists())->toBeFalse();
    }
})->with([false, true]);
