<?php

declare(strict_types=1);

use App\Actions\Operations\CancelOperationAction;
use App\Actions\Operations\ExpireOperationAction;
use App\Domain\Engine\Engine;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Extensions\ExtensionStore;
use App\Domain\Instances\InstanceCompleteLocalPlan;
use App\Domain\Operations\OperationRunBudgets;
use App\Infrastructure\Swamp\SwampCommandStep;
use App\Jobs\Operations\ReconcileSwampOperations;
use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Models\Instance;
use App\Models\InstanceRemoval;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Project;
use Illuminate\Http\Client\Request;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Http;
use Illuminate\Support\Str;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

beforeEach(function (): void {
    $database = tempnam(sys_get_temp_dir(), 'orbit-gateway-test-complete-');
    config(['database.connections.sqlite.database' => $database, 'orbit.rust_instance_complete_prepared' => true,
        'orbit.rust_engine_socket' => '/test/engine.sock', 'orbit.engine.kinds' => ['instance.create']]);
    DB::purge('sqlite');
    $this->beforeApplicationDestroyed(static function () use ($database): void {
        DB::purge('sqlite');
        unlink($database);
    });
    expect(Artisan::call('migrate', ['--force' => true]))->toBe(0);
    app(ExtensionStore::class)->set('conn', true);
    Bus::fake();

    $node = static fn (string $name, string $address): Node => Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => $name, 'platform' => 'linux', 'status' => 'active', 'wireguard_ip' => $address,
        'public_ssh_host' => $address, 'user' => 'orbit',
    ]));
    $gateway = $node('gateway', '10.44.0.1');
    $gateway->roles()->create(['role' => 'gateway', 'status' => 'active']);
    $this->owner = $node('owner', '10.44.0.2');
    $this->owner->roles()->create(['role' => 'app-dev', 'status' => 'active']);
    $this->owner->forceFill(['instance_bridge' => '10.253.0.0/24'])->save();
    $this->owner->accessibleNodes()->attach($gateway);
    $this->other = $node('other', '10.44.0.3');
    $project = Project::query()->create(['name' => 'tool', 'slug' => 'tool', 'type' => 'node-package', 'root' => '.',
        'repository_url' => 'https://github.com/example/tool.git', 'default_branch' => 'main']);
    $default = Instance::query()->create(['project_id' => $project->id, 'node_id' => $this->owner->id, 'name' => 'default',
        'checkout_path' => '/srv/tool/default', 'status' => 'active']);
    $this->clone = Instance::query()->create(['project_id' => $project->id, 'node_id' => $this->owner->id, 'name' => 'prepared',
        'checkout_path' => '/srv/tool/prepared', 'status' => 'source_resolved', 'starting_commit' => str_repeat('a', 40),
        'first_setup_pending' => true, 'failed_step' => 'complete', 'error_code' => 'instance.previous_failure']);
    foreach ([$default, $this->clone] as $instance) {
        InstanceRuntime::query()->create(['instance_id' => $instance->id, 'node_id' => $this->owner->id,
            'incus_project' => 'orbit-instances', 'container_name' => 'instance-'.$instance->id, 'bridge_address' => '10.253.0.'.(10 + $instance->id),
            'runtime_version' => 'fixture', 'agent_version' => 'fixture', 'power_state' => 'running',
            ...($instance->is($default) ? [] : ['clone_source_instance_id' => $default->id, 't3_port' => 3800, 'container_server' => 't3'])]);
    }
    ConnEnvironment::query()->forceCreate(['environment_id' => 'env-prepared', 'label' => 'prepared', 'url' => 'http://10.44.0.2:3800',
        'node_id' => $this->owner->id, 'instance_id' => $this->clone->id, 'admin_session' => 'fixture-session',
        'admin_session_expires_at' => now()->addDay(), 'registered_at' => now()]);
    $this->create = Operation::query()->create(['kind' => 'instance.create', 'target_type' => 'instance',
        'target_id' => $this->clone->id, 'node_id' => $this->owner->id, 'status' => 'succeeded', 'finished_at' => now(),
        'input' => ['route_id' => null, 'ssh_execution' => ['target' => ['user' => 'orbit']],
            'direct_provisioning' => ['container' => ['clone' => [], 'processes' => []]]],
        'result' => ['services' => 'seed']]);
    $this->url = '/api/v1/instances/'.$this->clone->id.'/complete';
    $this->withServerVariables(['REMOTE_ADDR' => $this->owner->wireguard_ip]);
    $store = stat($database);
    $this->worker = ['plans' => [InstanceCompleteLocalPlan::Name], 'store' => ['device' => $store['dev'], 'inode' => $store['ino']]];
});

function recordCompleteClaim(Operation $operation): void
{
    $started = Engine::nowMs();
    $operation->forceFill(['status' => 'running', 'started_at' => now(), 'dispatched_at' => now(), 'sequence' => $operation->sequence + 1,
        'state' => [...($operation->state ?? []), 'engine' => [...$operation->state['engine'], 'budget_seconds' => 1800,
            'deadline_ms' => $started + 1_800_000, 'started_ms' => $started, 'finished_ms' => $started,
            'outcome' => ['instance_id' => $operation->target_id, 'operation_id' => $operation->id, 'node_id' => $operation->node_id,
                'create_operation_id' => $operation->input['create_operation_id'], 'ready' => true]]]])->save();
}

it('keeps the ordinary owner, full queued receipt and authorized replay through PHP projection', function (): void {
    $level = null;
    Http::fake([
        '*/engine/local-plans' => function () use (&$level) {
            $level = DB::transactionLevel();

            return Http::response($this->worker);
        },
        '*/engine/event' => static function (Request $request) {
            recordCompleteClaim(Operation::query()->findOrFail($request['operation']));

            return Http::response(status: 204);
        },
    ]);
    $bus = $this->mock(MachineBus::class);
    $bus->shouldReceive('publishStart')->once()->andReturnUsing(static fn (int $id) => app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $id]));

    $this->withServerVariables(['REMOTE_ADDR' => $this->other->wireguard_ip])->postJson($this->url)->assertForbidden();
    Http::assertNothingSent();
    $this->withServerVariables(['REMOTE_ADDR' => $this->owner->wireguard_ip]);
    $headers = ['Idempotency-Key' => 'complete-r5'];
    $receipt = $this->postJson($this->url, [], $headers)->assertAccepted()->assertJsonPath('data.status', 'queued')
        ->assertJsonPath('data.triggered_by', 'node:'.$this->owner->id)->assertJsonPath('data.sequence', 1)
        ->assertJsonPath('data.input.create_operation_id', $this->create->id)->assertJsonPath('data.input.direct_provisioning.container.processes', []);
    $id = $receipt->json('data.id');
    $stored = Operation::query()->findOrFail($id);
    expect($level)->toBe(0)->and($stored->status->value)->toBe('succeeded')->and($stored->lock_key)->toBeNull()
        ->and($stored->state['engine']['start_pending'])->toBeFalse()->and($stored->state)->not->toHaveKey('swamp_start')
        ->and($this->clone->refresh()->first_setup_pending)->toBeFalse()->and($this->clone->status->value)->toBe('active')
        ->and($this->clone->error_code)->toBeNull();
    $this->getJson('/api/v1/operations/'.$id)->assertOk()->assertJsonPath('data.result.ready', true)->assertJsonMissingPath('data.input.direct_provisioning');
    $this->postJson($this->url, [], $headers)->assertAccepted()->assertJsonPath('data.id', $id)->assertJsonPath('data.status', 'succeeded');
    Http::assertSentCount(2);
    Bus::assertNotDispatched(StartAdmittedSwampRun::class);
    $this->assertDatabaseCount('operation_engine_steps', 0);
});

it('leaves a different plan or a different caller on the stock path', function (bool $caller): void {
    if ($caller) {
        $this->other->accessibleNodes()->attach($this->owner);
        $this->withServerVariables(['REMOTE_ADDR' => $this->other->wireguard_ip]);
    } else {
        $this->create->update(['result' => ['services' => 'run']]);
    }
    Http::fake(['*/engine/local-plans' => Http::response($this->worker)]);
    $this->mock(MachineBus::class)->shouldNotReceive('publishStart');
    $id = $this->postJson($this->url)->assertAccepted()->json('data.id');
    expect(RustLocalOperation::owns(Operation::query()->findOrFail($id)))->toBeFalse();
    Bus::assertDispatched(StartAdmittedSwampRun::class);
})->with([true, false]);

it('keeps lost start recoverable and only acknowledges a failed projection after scheduling its retry', function (): void {
    $this->freezeSecond();
    Http::fake(['*/engine/local-plans' => Http::response($this->worker), '*/engine/event' => Http::response(status: 204)]);
    $bus = $this->mock(MachineBus::class);
    $bus->shouldReceive('publishStart')->once()->andThrow(new RuntimeException('fixture start lost'));
    $operation = Operation::query()->findOrFail($this->postJson($this->url)->assertAccepted()->json('data.id'));
    $this->travel(31)->seconds();
    $bus->shouldReceive('publishStart')->once()->with($operation->id);
    (new ReconcileSwampOperations)->handle(app(SwampCommandStep::class), app(ExpireOperationAction::class));
    expect($operation->refresh()->status->value)->toBe('queued');
    app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    expect($operation->refresh()->sequence)->toBe(1);

    recordCompleteClaim($operation);
    DB::unprepared("create trigger fixture_projection_refusal before update of status on instances when new.status = 'active'
        begin select raise(ABORT, 'fixture projection refused'); end");
    $deliver = fn (string $subject) => app(Engine::class)->onEvent($subject, ['operation' => $operation->id]);
    $bus->shouldReceive('scheduleDeadline')->once()->with($operation->id, 'projection', 1, Engine::nowMs() + 2000)
        ->andThrow(new RuntimeException('fixture retry publish lost'));
    expect(fn () => $deliver('orbit.engine.start'))->toThrow(RuntimeException::class, 'fixture retry publish lost');
    expect($operation->refresh()->state['engine']['finish_attempts'])->toBe(1)
        ->and($operation->state['engine']['finish_retry_ms'])->toBeNull()->and($operation->lock_key)->not->toBeNull();
    $bus->shouldReceive('scheduleDeadline')->once()->with($operation->id, 'projection', 2, Engine::nowMs() + 4000);
    $deliver('orbit.engine.start');
    expect($operation->refresh()->state['engine']['finish_attempts'])->toBe(2)
        ->and($operation->state['engine']['start_pending'])->toBeTrue();
    $this->travel(4)->seconds();
    $deliver('orbit.engine.deadline');
    expect($operation->refresh()->error_code)->toBe('engine.projection_failed')->and($operation->lock_key)->toBeNull()
        ->and($operation->state['engine']['finish_attempts'])->toBe(3)
        ->and($operation->state['engine']['start_pending'])->toBeFalse()
        ->and($this->clone->refresh()->status->value)->toBe('source_resolved');
    $sequence = $operation->sequence;
    $deliver('orbit.engine.deadline');
    expect($operation->refresh()->sequence)->toBe($sequence);
});

it('uses stock pre-claim versus post-claim cancellation and protects a removing Instance', function (bool $claimed, bool $removing): void {
    Http::fake(['*/engine/local-plans' => Http::response($this->worker), '*/engine/event' => Http::response(status: 204)]);
    $bus = $this->mock(MachineBus::class);
    $bus->shouldReceive('publishStart')->once();
    $operation = Operation::query()->findOrFail($this->postJson($this->url)->assertAccepted()->json('data.id'));
    if ($claimed) {
        recordCompleteClaim($operation);
        $bus->shouldReceive('nudge')->once()->with($operation->id, Mockery::pattern('/^cancel-\\d+$/'));
    }
    if ($removing) {
        $removal = InstanceRemoval::query()->create(['id' => Str::uuid()->toString(), 'requested_instance_id' => $this->clone->id,
            'requested_name' => $this->clone->name, 'force' => true, 'inventory_digest' => str_repeat('f', 64), 'total' => 1,
            'status' => 'removing', 'current_step' => 'source_preparation']);
        $removal->members()->create(['position' => 0, 'instance_id' => $this->clone->id, 'project_id' => $this->clone->project_id,
            'node_id' => $this->owner->id, 'name' => $this->clone->name, 'environment' => 'development', 'source_layout' => $this->clone->source_layout,
            'checkout_path' => $this->clone->checkout_path, 'root' => $this->clone->root ?? $this->clone->project->root, 'branch' => $this->clone->branch,
            'starting_commit' => $this->clone->starting_commit, 'repository_identity' => $this->clone->project->repository_identity, 'runtime_published' => false,
            'common_repository_path' => $this->clone->checkout_path.'/.git', 'source_identity' => 'fixture-checkout',
            'source_digest' => str_repeat('e', 64), 'linked_worktree_paths' => []]);
        $this->clone->update(['status' => 'removing']);
    }
    $cancelled = app(CancelOperationAction::class)->execute($operation);
    if ($claimed) {
        expect($cancelled->status->value)->toBe('running')->and($cancelled->lock_key)->not->toBeNull();
        app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    }
    $terminal = $operation->refresh();
    expect($terminal->status->value)->toBe('cancelled')->and($terminal->lock_key)->toBeNull()
        ->and($terminal->state['engine']['start_pending'])->toBeFalse()
        ->and($terminal->error_code)->toBe($claimed ? 'operation.cancelled' : null)
        ->and($terminal->result['ready'] ?? null)->toBe($claimed ? false : null)
        ->and($terminal->result['recovery']['retry']['new_idempotency_key'] ?? null)->toBe($removing ? null : true)
        ->and($this->clone->refresh()->error_code)->toBe($removing ? 'instance.previous_failure' : 'operation.cancelled');
})->with([[false, false], [true, false], [false, true], [true, true]]);

it('verifies unclaimed expiry separately and releases started expiry strictly after the stale threshold', function (bool $claimed): void {
    $this->freezeSecond();
    Http::fake(['*/engine/local-plans' => Http::response($this->worker), '*/engine/event' => Http::response(status: 204)]);
    $bus = $this->mock(MachineBus::class);
    $bus->shouldReceive('publishStart')->once();
    $operation = Operation::query()->findOrFail($this->postJson($this->url)->assertAccepted()->json('data.id'));
    if ($claimed) {
        recordCompleteClaim($operation);
        $bus->shouldReceive('nudge')->once()->with($operation->id, Mockery::pattern('/^nudge-\\d+$/'));
    }
    $seconds = $claimed ? 1800 : 600;
    expect(OperationRunBudgets::seconds($operation))->toBe($seconds);
    $this->travel($seconds)->seconds();
    $expire = app(ExpireOperationAction::class);
    $expired = $expire->execute($operation);
    expect($expired->status->value)->toBe('failed')->and($expired->error_code)->toBe('operation.timed_out')
        ->and($expired->lock_key)->toBe('instance:'.$this->clone->id)
        ->and($expired->state['native_timeout']['budget_seconds'])->toBe($seconds)
        ->and(isset($expired->state['overdue_since']))->toBe($claimed)
        ->and($expired->state['native_timeout']['no_run_verified_at'] ?? null)->toBeNull();
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    expect($operation->refresh()->sequence)->toBe($expired->sequence)->and($this->clone->refresh()->status->value)->toBe('source_resolved');
    (new ReconcileSwampOperations)->handle(app(SwampCommandStep::class), $expire);
    $operation->refresh();
    if ($claimed) {
        expect($operation->lock_key)->not->toBeNull();
        $this->travel(60)->minutes();
        expect($expire->releaseStaleHolds())->toBe(0);
        $this->travel(1)->second();
        expect($expire->releaseStaleHolds())->toBe(1)
            ->and($operation->refresh()->state['native_timeout']['native_terminal_status'])->toBe('unproven');
    } else {
        expect($operation->state['native_timeout']['no_run_verified_at'])->not->toBeNull();
    }
    expect($operation->refresh()->lock_key)->toBeNull();
})->with([true, false]);

it('allows a checked projection to win before the timeout write even after the clock is due', function (): void {
    $this->freezeSecond();
    Http::fake(['*/engine/local-plans' => Http::response($this->worker), '*/engine/event' => Http::response(status: 204)]);
    $this->mock(MachineBus::class)->shouldReceive('publishStart')->once();
    $operation = Operation::query()->findOrFail($this->postJson($this->url)->assertAccepted()->json('data.id'));
    recordCompleteClaim($operation);
    $this->travel(1801)->seconds();
    $engine = app(Engine::class);
    $engine->onEvent('orbit.engine.start', ['operation' => $operation->id]);
    $settled = app(ExpireOperationAction::class)->execute($operation->refresh());
    expect($settled->status->value)->toBe('succeeded')->and($settled->result['ready'])->toBeTrue()
        ->and($settled->lock_key)->toBeNull()->and($this->clone->refresh()->status->value)->toBe('active');
    $sequence = $settled->sequence;
    $engine->onEvent('orbit.engine.deadline', ['operation' => $operation->id]);
    expect($settled->refresh()->sequence)->toBe($sequence);
});
