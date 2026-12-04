<?php

declare(strict_types=1);

namespace App\Domain\Firewall;

use App\Domain\Engine\Engine;
use App\Domain\Engine\EngineDefinition;
use App\Domain\Engine\EngineRun;
use App\Domain\Engine\NodeReadBus;
use App\Domain\Engine\StepSpec;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Support\ValidatedData;
use LogicException;

/**
 * `firewall:allow`, `firewall:deny` and `firewall:remove` on the state machine (ADR 0271; docs/cli/firewall/allow.mmd). One
 * step: the desired-state primitive `ufw.ensure_rule` on the rule's Node, from the intent the Gateway admitted. The Node reads
 * its own table, places the rule, applies, checks and answers how many changes it made. The end records through the kind's
 * own projection, as a Swamp run's end did.
 */
final readonly class FirewallEngineFlow implements EngineDefinition
{
    /** The kinds this flow runs, each bound to it (`EngineKinds::Definitions` gathers them). */
    public const array Binding = [
        'firewall.allow' => self::class,
        'firewall.deny' => self::class,
        'firewall.remove' => self::class,
    ];

    public function __construct(private FirewallIntentProjection $projection) {}

    public static function owns(Operation $operation): bool
    {
        return isset(self::Binding[$operation->kind]) && Engine::owns($operation);
    }

    public function requireExecutor(int $node): void
    {
        $report = app(NodeReadBus::class)->capabilities($node, hrtime(true) / 1e9 + 2);
        if (! in_array('ufw.ensure_rule', $report['actions'] ?? [], true)) {
            throw new ResourceOperationException('firewall.executor_unavailable', 'The Node\'s executor cannot apply firewall rules.',
                409, details: ['reason' => $report === null ? 'no_report' : 'unsupported']);
        }
    }

    /** @param array<string, mixed> $input */
    public function start(string $kind, int $node, array $input, ?string $requestId): Operation
    {
        $store = app(OperationStore::class);
        $operation = $store->create($kind, 'node_firewall', $node, $node, $input, 'operator', $requestId,
            lockKey: OperationStore::lockKey('node_firewall', $node));
        if ($operation->wasRecentlyCreated) {
            app(Engine::class)->start($operation, static fn () => $store->change($operation, [
                'dispatched_at' => now(), 'state' => [...($operation->state ?? []), 'swamp_run_id' => EngineRun::runIdOf($operation->id)],
            ]));
        }

        return $operation;
    }

    public function steps(Operation $operation): array
    {
        $node = self::node($operation);

        // The target is the Node itself: its firewall changes run one at a time.
        return [new StepSpec('ensure-0', $node, 'ufw.ensure_rule', (string) $node, budgetMs: 120_000, resendMs: 10_000)];
    }

    public function input(Operation $operation, string $step, EngineRun $run): array
    {
        $intent = ValidatedData::object($operation->input['firewall'] ?? []);
        $rule = ValidatedData::object($intent['rule'] ?? []);

        $protocol = ValidatedData::string($rule['protocol']);
        $retain = $rule['retain'] ?? false;
        if (is_array($retain)) {
            $tcp = ($retain['tcp'] ?? false) === true;
            $udp = ($retain['udp'] ?? false) === true;
            // The executor's existing order can target just the unowned protocol.
            if ($protocol === 'any' && $tcp !== $udp) {
                $protocol = $tcp ? 'udp' : 'tcp';
            }
            $retain = match ($protocol) {
                'tcp' => $tcp,
                'udp' => $udp,
                default => $tcp && $udp,
            };
        }

        return ['action' => ValidatedData::string($rule['action']), 'port' => ValidatedData::string($rule['port']),
            'protocol' => $protocol, 'source' => ValidatedData::string($rule['source']),
            'comment' => ValidatedData::string($rule['comment']), 'ensure' => ValidatedData::string($intent['ensure']),
            'retain' => $retain === true];
    }

    public function local(Operation $operation, string $step, EngineRun $run): string
    {
        throw new LogicException('The firewall flow has no Gateway step.');
    }

    public function finish(Operation $operation, EngineRun $run): void
    {
        $absent = (ValidatedData::object($operation->input['firewall'] ?? [])['ensure'] ?? null) === 'absent';
        $failed = $run->failed();
        // What happened on the Node comes first, as in the engine: a cancel counts only for a step that never ended.
        $data = match (true) {
            $failed !== null => ['status' => 'failed', 'error_code' => $failed->error_code,
                'failure' => ['failed_step' => $failed->name, 'stderr_recorded' => false], 'result' => ['error_code' => $failed->error_code]],
            $run->succeeded() => ['status' => 'succeeded', 'error_code' => null, 'result' => ['backend' => $absent ? 'absent' : 'active',
                ...($run->changes() === 0 ? ['skipped' => $absent ? 'firewall.rule_absent' : 'firewall.rule_exists'] : [])]],
            default => ['status' => 'cancelled', 'error_code' => 'operation.cancelled', 'result' => []],
        };
        $this->projection->apply($operation, [...$data, ...$run->times()]);
    }

    private static function node(Operation $operation): int
    {
        $rule = ValidatedData::object(ValidatedData::object($operation->input['firewall'] ?? [])['rule'] ?? []);

        $node = $rule['node_id'] ?? $operation->node_id;

        return is_int($node) ? $node : throw new LogicException('A firewall intent names its Node.');
    }
}
