<?php

declare(strict_types=1);

use App\Actions\Processes\CreateProcessAction;
use App\Data\Processes\AddProcessData;
use App\Domain\Agents\AgentStateView;
use App\Domain\Operations\OperationStatus;
use App\Domain\Processes\ProcessRuntime;
use App\Domain\Processes\ProcessTargetType;
use App\Domain\Processes\RustProcessLifecycle;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentView\CacheAgentStateView;
use App\Infrastructure\Engine\RustReceiptSettlement;
use App\Infrastructure\Engine\UnitStability;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Models\Process;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\Queue;
use Tests\Support\RustExecutorFixture;

uses(LazilyRefreshDatabase::class);

const ProcessCreateActions = RustProcessLifecycle::CreateActions;
const ProcessCreateFeatures = [...RustProcessLifecycle::CreateFeatures, UnitStability::Feature];

beforeEach(function (): void {
    Queue::fake();
    $this->executor = RustExecutorFixture::install(['process.create.r1'], ProcessCreateActions, ProcessCreateFeatures, $this->beforeApplicationDestroyed(...));
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'apps', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.5',
        'public_ssh_host' => '10.44.0.5', 'user' => 'orbit', 'ssh_host_fingerprint' => 'SHA256:fingerprint',
    ]));
    $view = new CacheAgentStateView(Cache::store('array'));
    app()->instance(AgentStateView::class, $view);
    $view->putSubscriber(true, true, 1);
    $view->putNode($this->node->id, [], 'absent', 1, CacheAgentStateView::now(), null);
});

function processCreateData(Node $node, bool $start = false): AddProcessData
{
    return new AddProcessData(ProcessTargetType::Node, $node->id, 'worker', ProcessRuntime::Systemd,
        ['/usr/bin/sleep', 'infinity'], null, null, [], [], [], 'never', $start);
}

it('routes only a Node-owned plain systemd create to the executor', function (array $process, array $input, bool $engine): void {
    $model = new Process(['runtime' => 'systemd', 'runtime_config' => $process['runtime_config'] ?? ['command' => ['/bin/true']]]);
    $model->owner_type = $process['owner_type'] ?? Node::class;
    $model->owner_id = 7;
    $model->source_definition_id = $process['source_definition_id'] ?? null;
    $base = ['node_id' => 7, 'runtime' => 'systemd', 'variant' => 'systemd', 'on_demand' => false, 'desired' => 'stopped', 'vite' => null];

    expect(RustProcessLifecycle::engineCreate($model, [...$base, ...$input]))->toBe($engine);
})->with([
    'Node systemd, stopped' => [[], [], true],
    'Node systemd, started' => [[], ['desired' => 'running'], true],
    'docker (slice A2)' => [[], ['runtime' => 'docker', 'variant' => 'docker'], false],
    'Instance owner (slices B, C)' => [['owner_type' => 'instance'], [], false],
    'Gateway release host unit' => [[], ['container' => ['release' => 'r1']], false],
    'Instance container' => [[], ['container' => ['instance_id' => 3]], false],
    'Vite plan' => [[], ['vite_plan' => ['listener' => []]], false],
    'host Vite' => [[], ['variant' => 'vite', 'vite' => ['path' => '/x']], false],
    'preset' => [['runtime_config' => ['command' => ['/bin/true'], 'preset' => 'vp-dev']], [], false],
    'Project definition' => [['source_definition_id' => 4], [], false],
    'managed environment (AI Router collector)' => [['runtime_config' => ['command' => ['/bin/true'], 'environment' => ['TOKEN' => 'x']]], [], false],
    'on demand' => [[], ['on_demand' => true], false],
    'retired runtime' => [[], ['retired_runtime' => 'docker'], false],
    'another Node' => [[], ['node_id' => 8], false],
]);

it('admits a Node systemd create as one Rust receipt plan with no Swamp start', function (bool $start): void {
    $operation = app(CreateProcessAction::class)->admit(processCreateData($this->node, $start));
    $process = Process::query()->sole();
    $steps = OperationEngineStep::query()->where('operation_id', $operation->id)->pluck('action', 'name')->all();

    expect($operation->kind)->toBe('process.create')
        ->and($operation->lock_key)->toBe('process:'.$process->id)
        ->and($operation->state['engine']['owner'])->toBe('rust')
        ->and($operation->state['engine']['receipt_plan']['kind'])->toBe('process.create')
        ->and($operation->state)->not->toHaveKey('swamp_start')
        ->and($operation->input['desired'])->toBe($start ? 'running' : 'stopped')
        ->and($process->status)->toBe(LifecycleStatus::Provisioning)
        ->and($steps['check-account'])->toBe('account.read')
        ->and($steps['publish-unit'])->toBe('file.ensure')
        ->and(array_key_exists('final-stop', $steps))->toBe(! $start)
        ->and(array_key_exists('second-stability-read', $steps))->toBe($start)
        ->and(array_key_exists('check-mount', $steps))->toBe($start);
    Queue::assertNothingPushed();
})->with(['stopped' => [false], 'started' => [true]]);

it('refuses with process.executor_unavailable and records nothing when the executor cannot run the create', function (string $gap): void {
    match ($gap) {
        'worker without the plan' => $this->executor->plans = [],
        'Node without the owner-line guard' => $this->executor->features = array_values(array_diff(ProcessCreateFeatures, ['file.ensure.owner_line'])),
        'Node without an action' => $this->executor->actions = array_values(array_diff(ProcessCreateActions, ['account.read'])),
    };

    try {
        app(CreateProcessAction::class)->admit(processCreateData($this->node));
        $this->fail('The create was admitted.');
    } catch (ResourceOperationException $error) {
        expect([$error->errorCode, $error->status])->toBe(['process.executor_unavailable', 409]);
    }
    expect(Process::query()->count())->toBe(0)->and(Operation::query()->count())->toBe(0);
})->with(['worker without the plan', 'Node without the owner-line guard', 'Node without an action']);

/** Ends the admitted plan as the Rust worker would: each step's status, the run's outcome, then the Gateway's settlement. */
function processCreateSettle(Operation $operation, string $status, ?string $failedStep = null, ?string $code = null): Operation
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

it('settles a stopped create from its receipt: the Process becomes active and inactive', function (): void {
    $operation = processCreateSettle(app(CreateProcessAction::class)->admit(processCreateData($this->node)), 'succeeded');

    expect($operation->status)->toBe(OperationStatus::Succeeded)
        ->and($operation->result)->toBe(['ready' => true, 'state' => 'inactive'])
        ->and(Process::query()->sole()->status)->toBe(LifecycleStatus::Active);
});

it('names a unit file that is not this Process\'s own process.unit_foreign', function (): void {
    $operation = processCreateSettle(app(CreateProcessAction::class)->admit(processCreateData($this->node)), 'failed', 'publish-unit', 'file.owner_mismatch');
    $process = Process::query()->sole();

    expect($operation->status)->toBe(OperationStatus::Failed)
        ->and($operation->error_code)->toBe('process.unit_foreign')
        ->and($process->status)->toBe(LifecycleStatus::Failed)
        ->and($process->error_code)->toBe('process.unit_foreign');
});

it('names any other failed step operation.native_failed', function (): void {
    $operation = processCreateSettle(app(CreateProcessAction::class)->admit(processCreateData($this->node, true)), 'failed', 'second-stability-read', 'systemd.unit_unexpected');

    expect($operation->error_code)->toBe('operation.native_failed')
        ->and(Process::query()->sole()->status)->toBe(LifecycleStatus::Failed);
});
