<?php

declare(strict_types=1);

use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineRepeat;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\EngineStepRefusal;
use App\Domain\Engine\MachineBus;
use App\Domain\Engine\StepSpec;
use App\Domain\Executor\SignedExecutorOrder;
use App\Domain\Instances\InstanceFleetEngineFlow;
use App\Domain\Operations\OperationStatus;
use App\Models\Node;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;

uses(LazilyRefreshDatabase::class);

/** A machine bus that keeps the steps the engine sends and the deadlines it schedules. */
final class RepeatBus implements MachineBus
{
    /** @var list<string> */
    public array $sent = [];

    /** @var list<array{0: string, 1: int}> */
    public array $deadlines = [];

    public function publishOrder(int $node, SignedExecutorOrder $order, ?Closure $claim = null): void
    {
        if ($claim !== null && ! $claim()) {
            return;
        }
        $payload = json_decode((string) base64_decode(explode('.', $order->wire)[0], true), true, flags: JSON_THROW_ON_ERROR);
        $this->sent[] = explode(':', $payload['operation'])[1];
    }

    public function publishStart(int $operation): void {}

    public function scheduleDeadline(int $operation, string $step, int $sends, int $atMs): void
    {
        $this->deadlines[] = [$step, $atMs];
    }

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

/** A read that polls every 250 ms until its answer holds `ready`, for at most 2 s from its first send, then the step after it. */
final readonly class RepeatDefinition implements EngineDefinition, EngineRepeat
{
    public function __construct(private int $node) {}

    public function steps(Operation $operation): array
    {
        return [
            new StepSpec('poll', $this->node, 'http.probe', (string) $this->node, budgetMs: 10_000, resendMs: 5_000),
            new StepSpec('next', $this->node, 'file.read', (string) $this->node, ['poll']),
        ];
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        if ($step === 'next' && ($operation->input['refuse'] ?? false) === true) {
            throw new EngineStepRefusal('flow.deadline_passed', 'The flow sends no order past its deadline.');
        }

        return ['step' => $step];
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        throw new LogicException('No Gateway step.');
    }

    public function againAtMs(Operation $operation, string $step, array $line, EngineRun $run): ?int
    {
        $now = Engine::nowMs();
        $first = $run->steps[$step]->first_sent_ms ?? $now;

        return $step === 'poll' && ($line['stdout'] ?? null) !== 'ready' && $now < $first + 2_000 ? $now + 250 : null;
    }

    public function finish(Operation $operation, EngineRun $run): void
    {
        $operation->forceFill(['status' => $run->failed() !== null ? OperationStatus::Failed : ($run->succeeded() ? OperationStatus::Succeeded : OperationStatus::Cancelled)])->save();
    }
}

beforeEach(function (): void {
    config(['orbit.executor.signing_key' => base64_encode(sodium_crypto_sign_secretkey(sodium_crypto_sign_keypair()))]);
    $this->bus = new RepeatBus;
    $this->app->instance(MachineBus::class, $this->bus);
    $node = Node::withoutEvents(fn (): Node => Node::query()->create([
        'name' => 'app-dev', 'status' => 'active', 'platform' => 'linux', 'wireguard_ip' => '10.44.0.2', 'public_ssh_host' => '10.44.0.2', 'user' => 'orbit',
    ]));
    $this->node = $node->id;
    // A kind that is not receipt-bound, so its reads may repeat.
    $this->app->instance(InstanceFleetEngineFlow::class, new RepeatDefinition($node->id));
    $this->freezeTime();
    $this->operation = Operation::query()->forceCreate(['kind' => 'instance.fleet', 'status' => OperationStatus::Running, 'target_type' => 'instance', 'target_id' => 7,
        'node_id' => $node->id, 'input' => []]);
    $this->operation->forceFill(['state' => ['swamp_run_id' => 'engine-'.$this->operation->id]])->save();
    app(Engine::class)->start($this->operation);
    app(Engine::class)->onEvent('orbit.engine.start', ['operation' => $this->operation->id]);
    $this->receipt = fn (string $step, array $line) => app(Engine::class)->onReceipt(['node' => $this->node, 'line' => [
        'operation' => $this->operation->id.':'.$step, ...$line,
    ]]);
    $this->deadline = fn () => app(Engine::class)->onEvent('orbit.engine.deadline', ['operation' => $this->operation->id]);
    $this->step = fn (string $name): OperationEngineStep => OperationEngineStep::query()->where('operation_id', $this->operation->id)->where('name', $name)->firstOrFail();
});

it('sends a polling step again at the time the flow names, one order per poll, until its answer settles it', function (): void {
    ($this->receipt)('poll', ['status' => 'failed', 'code' => 'http.probe_unmet']);
    $poll = ($this->step)('poll');

    // The miss is not the step's end: it waits for its next send, on a scheduled deadline.
    expect([$poll->status, $poll->error_code, $poll->resend_at_ms])->toBe(['sent', null, Engine::nowMs() + 250])
        ->and($this->bus->deadlines)->toContain(['poll', Engine::nowMs() + 250])
        ->and($this->bus->sent)->toBe(['poll']);

    // A deadline before that time sends nothing.
    $this->travel(249)->milliseconds();
    ($this->deadline)();
    expect($this->bus->sent)->toBe(['poll']);

    $this->travel(1)->milliseconds();
    ($this->deadline)();
    expect($this->bus->sent)->toBe(['poll', 'poll'])
        ->and(($this->step)('poll')->sends)->toBe($poll->sends + 1);

    ($this->receipt)('poll', ['status' => 'output', 'stdout' => 'ready']);
    expect([($this->step)('poll')->status, ($this->step)('poll')->output])->toBe(['done', 'ready'])
        ->and($this->bus->sent)->toBe(['poll', 'poll', 'next']);
});

it('settles a poll as its last receipt left it once the flow names no time, and a failed poll fails the run', function (): void {
    ($this->receipt)('poll', ['status' => 'failed', 'code' => 'http.probe_unmet']);
    $this->travel(2)->seconds();
    ($this->deadline)();
    ($this->receipt)('poll', ['status' => 'failed', 'code' => 'http.probe_unmet']);

    expect([($this->step)('poll')->status, ($this->step)('poll')->error_code])->toBe(['failed', 'http.probe_unmet'])
        ->and($this->bus->sent)->toBe(['poll', 'poll'])
        ->and($this->operation->refresh()->status)->toBe(OperationStatus::Failed);
});

it('repeats nothing after a cancel: the poll\'s receipt ends the run', function (): void {
    $this->operation->refresh()->forceFill(['cancel_requested_at' => now()])->save();
    ($this->receipt)('poll', ['status' => 'failed', 'code' => 'http.probe_unmet']);

    expect(($this->step)('poll')->status)->toBe('failed')
        ->and($this->bus->deadlines)->not->toContain(['poll', Engine::nowMs() + 250])
        ->and($this->operation->refresh()->status->terminal())->toBeTrue();
});

it('bounds every repeat by the step budget from its first send', function (): void {
    ($this->receipt)('poll', ['status' => 'failed', 'code' => 'http.probe_unmet']);
    $this->travel(10_001)->milliseconds();
    ($this->deadline)();

    expect([($this->step)('poll')->status, ($this->step)('poll')->error_code])->toBe(['failed', 'engine.step_budget_exceeded'])
        ->and($this->operation->refresh()->status)->toBe(OperationStatus::Failed);
});

it('fails a step whose input the flow refuses by design with the flow\'s own code, and sends no order', function (): void {
    $this->operation->refresh()->forceFill(['input' => ['refuse' => true]])->save();

    ($this->receipt)('poll', ['status' => 'output', 'stdout' => 'ready']);

    expect([($this->step)('next')->status, ($this->step)('next')->error_code])->toBe(['failed', 'flow.deadline_passed'])
        ->and($this->bus->sent)->toBe(['poll'])
        ->and($this->operation->refresh()->status)->toBe(OperationStatus::Failed);
});
