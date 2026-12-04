<?php

declare(strict_types=1);

namespace App\Domain\Analytics;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Nodes\ManagedNodeEligibility;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Process;
use App\Support\ValidatedData;

final readonly class RustAnalyticsUpdate
{
    public const string Kind = 'analytics.update';

    private const array Labels = ['orbit.managed', 'orbit.container.kind', 'orbit.process.id', 'orbit.process.spec'];

    public function __construct(private RustReceiptPlan $worker, private StartOperationAction $operations) {}

    public static function assertAvailable(int $node, int $process): void
    {
        $held = Operation::query()->whereIn('status', OperationStatus::openValues())
            ->where(fn ($query) => $query->where(fn ($query) => $query->where('target_type', 'process')->where('target_id', $process))
                ->orWhere(fn ($query) => $query->where('node_id', $node)->where(fn ($query) => $query->where('kind', 'node.remove')
                    ->orWhere(fn ($query) => $query->whereIn('kind', ['node.role_add', 'node.role_converge', 'node.role_remove', 'node.role_relocate'])
                        ->where('input->role', RoleName::Analytics->value)))))
            ->exists();
        if ($held) {
            throw new ResourceOperationException('operation.target_busy', 'Another Operation owns the Plausible Process or Analytics role.', 409);
        }
    }

    /** @param array<string,mixed> $input
     * @return array<string,array<string,mixed>>|null
     */
    public function plan(Node $node, array $input): ?array
    {
        if (app(OperationIdempotency::class)->parent(self::Kind) !== null || OperationVersions::admit(self::Kind) !== 1
            || ! app(ManagedNodeEligibility::class)->allows($node)
            || ! $this->worker->available(self::Kind, $node->id, ['docker.container.read', 'http.probe'], ['docker.container.read_membership'])) {
            return null;
        }
        $after = ValidatedData::object($input['after']);
        $read = ['name' => $after['container'], 'labels' => self::Labels, 'timeout_seconds' => 3];
        $observation = $this->worker->read($node->id, ['container' => ['docker.container.read', $read]])['container'] ?? [];
        $labels = $observation['labels'] ?? null;
        if (! is_array($labels) || $labels != array_combine(self::Labels, ['true', 'process', (string) ValidatedData::integer($input['process_id']), $after['spec']])
            || ($observation['status'] ?? null) !== 'running' || ($observation['image'] ?? null) !== $after['image']
            || ! is_string($observation['id'] ?? null) || ! is_string($observation['started_at'] ?? null)) {
            return null;
        }

        return [
            'verify-container' => ['action' => 'docker.container.read', 'input' => $read,
                'expect' => array_intersect_key($observation, array_flip(['id', 'started_at', 'status', 'image', 'labels']))],
            'check-health' => ['action' => 'http.probe', 'input' => ['url' => $input['health_url'], 'budget_ms' => 15_000]],
        ];
    }

    /** @param array<string,mixed> $input
     * @param  array<string,array<string,mixed>>  $plan
     */
    public function admit(Node $node, Process $process, array $input, array $plan): Operation
    {
        $operation = $this->operations->execute(self::Kind, 'node', $node->id, $node->id, $input,
            'operator', request()->attributes->getString('orbit.request_id'), lockKey: OperationStore::lockKey('process', $process->id), start: false);
        $this->worker->bind($operation, $plan);

        return $operation;
    }
}
