<?php

declare(strict_types=1);

use App\Domain\Engine\Engine;
use App\Domain\Engine\MachineBus;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Schedules\ScheduleRuntimeAccount;
use App\Domain\Schedules\ScheduleRuntimeAccountResolver;
use App\Infrastructure\Schedules\RustScheduleEnable;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Project;
use App\Models\Schedule;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Http\Client\Request as ClientRequest;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;

uses(LazilyRefreshDatabase::class);

beforeEach(function (): void {
    config(['orbit.rust_schedule_enable_socket' => '/test/schedule.sock', 'orbit.rust_engine_socket' => '/test/engine.sock',
        'orbit.engine.kinds' => ['schedule.enable']]);

    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'app-dev', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.2',
        'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $this->node->roles()->create(['role' => RoleName::AppDev, 'status' => 'active']);
    $project = Project::query()->create(['slug' => 'timer-proof', 'name' => 'Timer proof', 'type' => 'laravel-package',
        'repository_url' => 'https://github.com/orbit-test/timer.git', 'default_branch' => 'main', 'root' => '.']);
    $this->instance = Instance::query()->create(['project_id' => $project->id, 'node_id' => $this->node->id, 'name' => 'timer-owner',
        'checkout_path' => '/home/orbit/timer', 'status' => 'active', 'provisioning_step' => 'active', 'source_is_laravel' => false]);
    $this->schedule = Schedule::query()->create(['target_type' => 'instance', 'target_id' => $this->instance->id, 'host_node_id' => $this->node->id,
        'name' => 'future-timer', 'calendar' => gmdate('Y-m-d H:i:s', time() + 86400).' UTC', 'command' => '/bin/true',
        'timeout_seconds' => 60, 'desired_timer_state' => 'disabled', 'status' => 'active', 'trigger' => 'node']);
    $this->request = Request::create("/api/v1/schedules/{$this->schedule->id}/activate", 'POST', server: ['REMOTE_ADDR' => $this->node->wireguard_ip]);
    $this->request->setUserResolver(fn (): Node => $this->node);
    $this->request->attributes->set('orbit.request_id', 'schedule-enable-test');
});

it('forwards only a qualified first activation and replays its original durable Operation', function (): void {
    $this->mock(ScheduleRuntimeAccountResolver::class)->shouldReceive('resolve')->once()
        ->andReturn(new ScheduleRuntimeAccount('orbit', 'orbit', '/home/orbit', '/bin/bash'));
    $bus = $this->mock(MachineBus::class);
    $bus->shouldReceive('nodeActions')->once()->with($this->node->id)->andReturn(['systemd.unit.ensure']);
    $bus->shouldReceive('nodeFeatures')->once()->with($this->node->id)->andReturn(['systemd.unit.strict', 'systemd.unit.strict_parity']);
    $fingerprint = str_repeat('a', 64);
    Http::fake(function (ClientRequest $request) use ($fingerprint) {
        expect($request->url())->toBe("http://127.0.0.1/api/v1/schedules/{$this->schedule->id}/activate")
            ->and($request->hasHeader('Idempotency-Key', 'enable-once'))->toBeTrue()
            ->and($request->hasHeader('X-Orbit-Ingress-Fingerprint', $fingerprint))->toBeTrue();
        $input = $request['input'];
        expect($input)->toMatchArray(['id' => $this->schedule->id, 'node_id' => $this->node->id, 'caller_node_id' => $this->node->id,
            'command' => ['$secret' => 'schedule.command', 'id' => $this->instance->id], 'command_hash' => hash('sha256', '/bin/true'),
            'working_directory' => $this->instance->checkout_path, 'desired' => 'disabled']);
        $operation = Operation::query()->create(['kind' => 'schedule.enable', 'target_type' => 'instance_schedules',
            'target_id' => $this->instance->id, 'node_id' => $this->node->id, 'input' => $input, 'status' => 'queued',
            'idempotency_key' => 'enable-once', 'idempotency_fingerprint' => $fingerprint,
            'lock_key' => 'schedule:'.$this->schedule->id, 'state' => ['engine' => ['owner' => 'rust']]]);

        return Http::response(['operation' => $operation->id], 202);
    });

    app(OperationIdempotency::class)->under('schedule.enable', 'enable-once', $fingerprint, function (): void {
        $adapter = app(RustScheduleEnable::class);
        $operation = $adapter->admit($this->request, $this->schedule);
        $this->schedule->update(['desired_timer_state' => 'enabled']);
        expect($operation->kind)->toBe('schedule.enable')
            ->and($adapter->admit($this->request, $this->schedule)?->id)->toBe($operation->id);
    });
    Http::assertSentCount(1);
});

it('passes recurring and already-due timer calendars to ordinary PHP admission', function (string $calendar): void {
    Http::fake();
    $this->schedule->update(['calendar' => $calendar]);

    expect(app(RustScheduleEnable::class)->admit($this->request, $this->schedule))->toBeNull();
    Http::assertNothingSent();
})->with(['*-*-* 13:15:00 UTC', '2020-01-02 13:15:00 UTC']);

it('projects a committed Rust timer failure through the stock Schedule completion', function (): void {
    Http::fake(['http://127.0.0.1/engine/receipt' => Http::response('', 204)]);
    $operation = Operation::query()->create(['kind' => 'schedule.enable', 'target_type' => 'instance_schedules',
        'target_id' => $this->instance->id, 'node_id' => $this->node->id,
        'input' => ['id' => $this->schedule->id, 'created' => false], 'status' => 'running',
        'lock_key' => 'schedule:'.$this->schedule->id]);
    $operation->update(['state' => ['swamp_run_id' => 'engine-'.$operation->id,
        'engine' => ['owner' => 'rust', 'started_ms' => Engine::nowMs() - 10, 'finished_ms' => Engine::nowMs()]]]);
    OperationEngineStep::query()->create(['operation_id' => $operation->id, 'name' => 'timer', 'node_id' => $this->node->id,
        'action' => 'systemd.unit.ensure', 'target' => "{$this->node->id}:schedule-{$this->schedule->id}",
        'after' => [], 'status' => 'failed', 'budget_ms' => 60_000, 'resend_ms' => 10_000, 'error_code' => 'unit.read_failed']);

    app(Engine::class)->onReceipt(['node' => $this->node->id, 'line' => ['operation' => "{$operation->id}:timer"]]);

    expect($operation->refresh()->error_code)->toBe('operation.native_failed')
        ->and($operation->failed_step)->toBe('check_timer')
        ->and($operation->state['native_failure']['detail'])->toBe('schedule.ensure_timer schedule.read_failed')
        ->and($operation->lock_key)->toBeNull()
        ->and($this->schedule->refresh()->desired_timer_state->value)->toBe('disabled');
});
