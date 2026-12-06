<?php

declare(strict_types=1);

use App\Actions\Processes\RestartProcessAction;
use App\Actions\Processes\StartProcessAction;
use App\Actions\Processes\StopProcessAction;
use App\Domain\Agents\AgentStateView;
use App\Domain\Engine\RustHostControl;
use App\Domain\Operations\OperationStatus;
use App\Domain\Processes\ProcessControlEngineFlow;
use App\Domain\Processes\RustProcessLifecycle;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Queue;
use Tests\Support\RustExecutorFixture;

uses(LazilyRefreshDatabase::class);

const ProcessControlActions = [
    ProcessControlEngineFlow::UnitAction, ProcessControlEngineFlow::ContainerAction, ProcessControlEngineFlow::UnitReadAction,
    ProcessControlEngineFlow::UnitRestartAction, ProcessControlEngineFlow::ContainerReadAction, ProcessControlEngineFlow::ContainerRestartAction,
];
const ProcessControlFeatures = [
    ...ProcessControlEngineFlow::UnitFeatures, ...ProcessControlEngineFlow::ContainerFeatures, ...ProcessControlEngineFlow::UnitReadFeatures,
    ...ProcessControlEngineFlow::UnitRestartFeatures, ...ProcessControlEngineFlow::ContainerReadFeatures, ...ProcessControlEngineFlow::ContainerRestartFeatures,
];

beforeEach(function (): void {
    Queue::fake();
    $this->executor = RustExecutorFixture::install(['process.start.r1', 'process.stop.r1', 'process.restart.r1'], ProcessControlActions,
        ProcessControlFeatures, $this->beforeApplicationDestroyed(...));
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'apps', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.5',
        'public_ssh_host' => '10.44.0.5', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fingerprint',
    ]));
    $view = new CacheAgentStateView(Cache::store('array'));
    app()->instance(AgentStateView::class, $view);
    $view->putSubscriber(true, true, 1);
    $view->putNode($this->node->id, [], 'absent', 1, CacheAgentStateView::now(), null);
});

function processControlProcess(Node $node, string $runtime = 'systemd', string $desired = 'running'): Process
{
    return Process::withoutEvents(fn (): Process => Process::query()->create([
        'owner_type' => Node::class, 'owner_id' => $node->id, 'name' => $runtime === 'docker' ? 'cache' : 'worker', 'runtime' => $runtime,
        'runtime_config' => $runtime === 'docker' ? ['image' => 'redis:7', 'command' => ['redis-server']] : ['command' => ['/usr/bin/sleep', 'infinity']],
        'restart_policy' => 'always', 'desired_state' => $desired, 'status' => 'active',
    ]));
}

function processControlAdmit(string $verb, Process $process): Operation
{
    return match ($verb) {
        'start' => app(StartProcessAction::class)->admit($process),
        'stop' => app(StopProcessAction::class)->admit($process),
        'restart' => app(RestartProcessAction::class)->admit($process),
    };
}

/** @return array<string, array<string,mixed>> */
function processControlSteps(Operation $operation): array
{
    return json_decode((string) DB::table('operations')->where('id', $operation->id)->value('state'), true)['engine']['receipt_plan']['steps'];
}

it('routes only a Node\'s own plain unit or container control to the executor', function (array $process, array $input, bool $engine): void {
    $model = new Process(['runtime' => $input['runtime'] ?? 'systemd', 'runtime_config' => $process['runtime_config'] ?? ['command' => ['/bin/true']]]);
    $model->owner_type = $process['owner_type'] ?? Node::class;
    $model->owner_id = 7;
    $model->source_definition_id = $process['source_definition_id'] ?? null;
    $base = ['node_id' => 7, 'runtime' => 'systemd', 'variant' => 'systemd', 'on_demand' => false, 'vite' => null];

    expect(RustProcessLifecycle::engineControl($model, [...$base, ...$input]))->toBe($engine);
})->with([
    'Node systemd' => [[], [], true],
    'Node docker' => [[], ['runtime' => 'docker', 'variant' => 'docker', 'image' => 'redis:7'], true],
    'docker without an admitted image' => [[], ['runtime' => 'docker', 'variant' => 'docker'], false],
    'Instance owner (slice B)' => [['owner_type' => 'instance'], [], false],
    'another Node' => [[], ['node_id' => 8], false],
    'container placement' => [[], ['container' => ['instance_id' => 3]], false],
    'Vite plan' => [[], ['vite_plan' => ['listener' => []]], false],
    'host Vite' => [[], ['variant' => 'vite', 'vite' => ['path' => '/x']], false],
    'release layout' => [[], ['directory' => '/srv/app'], false],
    'production release' => [[], ['production_control' => ['release' => 1]], false],
    'preset' => [['runtime_config' => ['command' => ['/bin/true'], 'preset' => 'vp-dev']], [], false],
    'Project definition' => [['source_definition_id' => 4], [], false],
    'on demand' => [[], ['on_demand' => true], false],
]);

it('admits a Node unit control as one Rust receipt plan with the engine\'s steps and no Swamp start', function (string $verb, array $names): void {
    $operation = processControlAdmit($verb, processControlProcess($this->node, desired: $verb === 'start' ? 'stopped' : 'running'));
    $steps = processControlSteps($operation);

    expect($operation->kind)->toBe('process.'.$verb)
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->state)->not->toHaveKey('swamp_start')
        ->and(RustHostControl::owns($operation))->toBeFalse()
        ->and(array_keys($steps))->toBe($names);
    if ($verb === 'restart') {
        expect($steps['read'])->toMatchArray(['action' => 'systemd.unit.read', 'receipt_expect' => []])
            ->not->toHaveKey('observe')
            ->and($steps['read']['input']['replay'])->toBe('first')
            ->and($steps['restart']['input_from'])->toBe(['step' => 'read', 'field' => 'invocation_id', 'target' => 'expect_invocation'])
            ->and($steps['restart']['receipt_expect'])->toBe([])
            ->and(OperationEngineStep::query()->where('operation_id', $operation->id)->pluck('success', 'name')->all())
            ->toEqual(['read' => 'output', 'restart' => 'output']);
    } else {
        expect($steps['converge']['input'])->toBe(['unit' => 'orbit-process-'.$operation->target_id.'-worker.service', 'enabled' => $verb === 'start',
            'state' => $verb === 'start' ? 'running' : 'stopped', 'budget_ms' => 20_000, 'strict' => true, ...($verb === 'stop' ? ['final_stop' => true] : [])]);
    }
    Queue::assertNothingPushed();
})->with(['start' => ['start', ['converge']], 'stop' => ['stop', ['converge']], 'restart' => ['restart', ['read', 'restart']]]);

it('admits a Node container control with parity on the admitted image, and a restart bound to the read run', function (): void {
    $process = processControlProcess($this->node, 'docker');
    $stop = processControlSteps(processControlAdmit('stop', $process))['converge'];
    $process->refresh()->forceFill(['status' => LifecycleStatus::Active])->save();
    Operation::query()->update(['status' => OperationStatus::Succeeded, 'lock_key' => null]);
    $restart = processControlSteps(processControlAdmit('restart', $process->refresh()));

    expect($stop)->toMatchArray(['action' => 'docker.container.ensure'])
        ->and($stop['input'])->toBe(['parity' => true, 'name' => 'orbit-process-'.$process->id.'-cache', 'state' => 'stopped', 'image' => 'redis:7', 'timeout_seconds' => 20])
        ->and($restart['read'])->toMatchArray(['action' => 'docker.container.read', 'receipt_expect' => []])
        ->not->toHaveKey('observe')
        ->and($restart['read']['input']['replay'])->toBe('first')
        ->and($restart['restart']['input_from'])->toBe([['step' => 'read', 'field' => 'id', 'target' => 'expect.id'],
            ['step' => 'read', 'field' => 'started_at', 'target' => 'expect.started_at']])
        ->and($restart['restart']['input'])->toMatchArray(['parity' => true, 'image' => 'redis:7', 'restart_seconds' => 60]);
});

it('uses the pinned image of the last successful Rust container create', function (string $verb, bool $updated): void {
    $process = processControlProcess($this->node, 'docker', $verb === 'start' ? 'stopped' : 'running');
    $reference = 'redis@sha256:'.str_repeat('a', 64);
    $install = ['target_type' => 'process', 'target_id' => $process->id, 'node_id' => $this->node->id,
        'status' => OperationStatus::Succeeded, 'input' => []];
    $create = Operation::query()->create([...$install, 'kind' => 'process.create', 'state' => [
        'engine' => ['owner' => 'rust', 'receipt_plan' => ['steps' => ['pull-image' => ['input' => ['image' => 'redis:7']]]]],
    ]]);
    OperationEngineStep::query()->create(['operation_id' => $create->id, 'name' => 'pull-image', 'node_id' => $this->node->id,
        'action' => 'docker.image.pull', 'target' => (string) $this->node->id, 'after' => [], 'status' => 'done',
        'budget_ms' => 300_000, 'resend_ms' => 15_000, 'output' => json_encode(['reference' => $reference], JSON_THROW_ON_ERROR)]);
    if ($updated) {
        Operation::query()->create([...$install, 'kind' => 'process.update']);
    }

    $steps = processControlSteps(processControlAdmit($verb, $process));
    $step = $verb === 'restart' ? 'restart' : 'converge';

    expect($steps[$step]['input']['image'])->toBe($updated ? 'redis:7' : $reference);
})->with([
    'start of the pinned create' => ['start', false],
    'stop of the pinned create' => ['stop', false],
    'restart of the pinned create' => ['restart', false],
    'restart after an update' => ['restart', true],
]);

it('refuses with process.executor_unavailable and records nothing when the executor cannot run the control', function (string $gap): void {
    $process = processControlProcess($this->node);
    match ($gap) {
        'worker without the plan' => $this->executor->plans = [],
        'Node without the strict unit' => $this->executor->features = array_values(array_diff(ProcessControlFeatures, ['systemd.unit.strict_parity'])),
        'Node without the restart' => $this->executor->actions = array_values(array_diff(ProcessControlActions, ['systemd.unit.restart'])),
    };

    expect(fn () => processControlAdmit($gap === 'Node without the restart' ? 'restart' : 'stop', $process))
        ->toThrow(ResourceOperationException::class, 'cannot run the Process control');
    expect(Operation::query()->count())->toBe(0)->and($process->refresh()->status)->toBe(LifecycleStatus::Active);
})->with(['worker without the plan', 'Node without the strict unit', 'Node without the restart']);

/** Ends the admitted plan as the Rust worker would, then the Gateway's settlement. */
function processControlSettle(Operation $operation, string $status, ?string $failedStep = null, ?string $code = null): Operation
{
    foreach (OperationEngineStep::query()->where('operation_id', $operation->id)->get() as $step) {
        $step->forceFill($step->name === $failedStep ? ['status' => 'failed', 'error_code' => $code] : ['status' => $failedStep === null ? 'done' : 'pending'])->save();
    }
    $engine = $operation->state['engine'];
    $operation->forceFill(['status' => OperationStatus::Running, 'state' => [...$operation->state, 'engine' => [...$engine,
        'started_ms' => (int) now()->subSecond()->getTimestampMs(), 'finished_ms' => (int) now()->getTimestampMs(),
        'receipt_outcome' => ['status' => $status, ...($failedStep === null ? [] : ['failed_step' => $failedStep])]]]])->save();
    app(RustReceiptSettlement::class)->apply($operation->id);

    return $operation->refresh();
}

it('settles a control as the engine did: the Process active with its state, or failed with the family\'s step and code', function (): void {
    $process = processControlProcess($this->node, desired: 'stopped');
    $started = processControlSettle(processControlAdmit('start', $process), 'succeeded');
    expect($started->status)->toBe(OperationStatus::Succeeded)
        ->and($started->result)->toBe(['ready' => true, 'state' => 'active'])
        ->and($process->refresh()->status)->toBe(LifecycleStatus::Active);

    $stopped = processControlSettle(processControlAdmit('stop', $process->refresh()), 'failed', 'converge', 'unit.missing');
    expect($stopped->error_code)->toBe('operation.native_failed')
        ->and($stopped->failed_step)->toBe('Stop the Process')
        ->and($stopped->state['native_failure']['detail'])->toBe('process.ensure_state process.unit_missing')
        ->and($process->refresh()->status)->toBe(LifecycleStatus::Failed);
});
