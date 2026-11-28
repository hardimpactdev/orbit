<?php

declare(strict_types=1);

use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\StepSpec;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Routes\RouteDestroyEngineFlow;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

/** A machine bus that sends nothing anywhere. */
final class StepSuccessBus implements MachineBus
{
    public function publishOrder(int $node, SignedExecutorOrder $order, ?Closure $claim = null): void
    {
        if ($claim !== null) {
            $claim();
        }
    }

    public function publishStart(int $operation): void {}

    public function scheduleDeadline(int $operation, string $step, int $sends, int $atMs): void {}

    public function nudge(int $operation, string $id): void {}

    public function putContent(int $node, string $content): array
    {
        return ['sha256' => hash('sha256', $content)];
    }

    public function nodeActions(int $node): array
    {
        return [];
    }

    public function nodeFeatures(int $node): array
    {
        return [];
    }

    public function nodeTargetActions(int $node): array
    {
        return [];
    }

    public function nodeClock(int $node): ?bool
    {
        return null;
    }
}

/** One `systemd.unit.ensure` that answers its count and one that reports its read-back, in parallel. */
final class StepSuccessDefinition implements EngineDefinition
{
    public function __construct(private int $node) {}

    public function steps(Operation $operation): array
    {
        return [
            new StepSpec('count', $this->node, 'systemd.unit.ensure', (string) $this->node),
            new StepSpec('report', $this->node, 'systemd.unit.ensure', (string) $this->node, success: 'output'),
        ];
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        return ['step' => $step];
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        throw new LogicException('no Gateway step');
    }

    public function finish(Operation $operation, EngineRun $run): void
    {
        $operation->forceFill(['status' => $run->failed() === null ? OperationStatus::Succeeded : OperationStatus::Failed, 'lock_key' => null])->save();
    }
}

beforeEach(function (): void {
    $pair = sodium_crypto_sign_keypair();
    config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey($pair))]);
    $this->app->instance(MachineBus::class, new StepSuccessBus);
    $this->node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'web', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $this->app->instance(RouteDestroyEngineFlow::class, new StepSuccessDefinition($this->node->id));
    $this->operation = Operation::query()->forceCreate(['kind' => 'route.destroy', 'status' => OperationStatus::Running, 'target_type' => 'route', 'target_id' => 7,
        'node_id' => $this->node->id, 'input' => [], 'lock_key' => OperationStore::lockKey('route', 7)]);
    $this->operation->forceFill(['state' => ['swamp_run_id' => 'engine-'.$this->operation->id]])->save();
    app(Engine::class)->start($this->operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $this->operation->id]);
    $this->receipt = fn (string $step, array $line) => app(Engine::class)->onReceipt([
        'node' => $this->node->id, 'line' => ['operation' => $this->operation->id.':'.$step, 'action' => 'systemd.unit.ensure', 'target' => (string) $this->node->id, ...$line],
    ]);
    $this->step = fn (string $step): OperationEngineStep => OperationEngineStep::query()->where('operation_id', $this->operation->id)->where('name', $step)->firstOrFail();
});

it('settles each fenced step by its own success status, the action\'s own when the step names none', function (): void {
    expect(($this->step)('count')->success)->toBeNull()->and(($this->step)('report')->success)->toBe('output');

    ($this->receipt)('count', ['status' => 'applied', 'changes' => 1]);
    ($this->receipt)('report', ['status' => 'output', 'stdout' => '{"changes":0,"active_state":"active"}']);

    expect(($this->step)('count'))->status->toBe('done')->output->toBe('1')
        ->and(json_decode((string) ($this->step)('report')->output, true))->toBe(['changes' => 0, 'active_state' => 'active'])
        ->and($this->operation->refresh()->status)->toBe(OperationStatus::Succeeded);
});

it('fails a fenced step whose receipt answers another success status than its own', function (string $step, array $line): void {
    ($this->receipt)($step, $line);

    expect(($this->step)($step))->status->toBe('failed')->error_code->toBe('engine.receipt_invalid');
})->with([
    'a count for the reporting step' => ['report', ['status' => 'applied', 'changes' => 1]],
    'output for the counting step' => ['count', ['status' => 'output', 'stdout' => '{}']],
]);
