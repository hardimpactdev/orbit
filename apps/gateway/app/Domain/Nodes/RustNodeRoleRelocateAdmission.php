<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\Engine\EngineRun;
use App\Domain\Engine\MachineBus;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStore;
use App\Domain\Operations\RoutePublicationHolds;
use App\Domain\Routes\RouteExecutionProof;
use App\Infrastructure\Engine\EngineBus;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\OperationEngineStep;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;
use Throwable;

final readonly class RustNodeRoleRelocateAdmission
{
    public const string Kind = 'node.role_relocate';

    public const string Plan = 'node.role_relocate.r1';

    public function __construct(private EngineBus $bus, private RustEngineWorker $worker, private OperationStore $store) {}

    public function enabled(): bool
    {
        return in_array(self::Kind, config()->array('orbit.rust_receipt_plans'), true);
    }

    /** @param list<int> $heldNodes */
    public function bind(Operation $operation, Node $target, Node $source, array $heldNodes): bool
    {
        if ($operation->kind !== self::Kind || $operation->node_id !== $target->id || $source->cluster_id !== $target->cluster_id
            || ! $operation->wasRecentlyCreated || ! $this->enabled()
            || NodeRole::query()->where('node_id', $source->id)->where('role', RoleName::Router)->exists()
            || ! $this->worker->supportsLocalPlan(self::Plan)
            || ! is_string($target->wireguard_ip) || filter_var($target->wireguard_ip, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false
            || ! app(RoutePublicationHolds::class)->holdsRun($operation, $heldNodes)) {
            return false;
        }

        $intent = ValidatedData::object($operation->input['intent']);
        $graph = $this->worker->roleRelocationManifest($intent, $target->wireguard_ip);
        if ($graph === null || $graph === []) {
            return false;
        }

        $requirements = [];
        foreach ($graph as $step) {
            $node = $step['node'];
            if ($node === 0) {
                continue;
            }
            if (! in_array($node, $heldNodes, true)) {
                return false;
            }
            $requirements[$node] ??= ['actions' => [], 'features' => []];
            $requirements[$node]['actions'][] = $step['action'];
            $requirements[$node]['features'] = [...$requirements[$node]['features'], ...$step['features']];
        }
        foreach (RouteExecutionProof::objects($intent['publications']) as $publication) {
            $node = ValidatedData::integer($publication['node_id']);
            if (! isset($requirements[$node])) {
                return false;
            }
            $requirements[$node]['features'][] = 'file.read_content';
        }
        foreach ($requirements as $node => $required) {
            if (! $this->bus->supportsNodePlan($node, array_values(array_unique($required['actions'])), array_values(array_unique($required['features'])))) {
                return false;
            }
        }

        $state = $operation->state ?? [];
        unset($state['swamp_start']);
        $now = now()->getTimestampMs();
        $seconds = OperationRunBudgets::seconds($operation);
        $fence = OperationStore::lockKey('node_role_relocate', ValidatedData::integer($intent['assignment_id']));
        $this->store->change($operation, ['lock_key' => $fence,
            'input' => [...$operation->input, '_relocate' => [...ValidatedData::object($operation->input['_relocate']), 'target_address' => $target->wireguard_ip]],
            'state' => [...$state, 'swamp_run_id' => EngineRun::runIdOf($operation->id), 'engine' => [
                'owner' => 'rust', 'start_pending' => true, 'admitted_ms' => $now, 'budget_seconds' => $seconds,
                'deadline_ms' => $now + 1000 * $seconds, 'receipt_plan' => [
                    'kind' => self::Kind, 'revision' => self::Plan, 'fence' => $fence, 'holds' => $heldNodes,
                ],
            ]],
        ]);
        foreach ($graph as $step) {
            OperationEngineStep::query()->create([
                'operation_id' => $operation->id, 'name' => $step['name'], 'node_id' => $step['node'],
                'target' => $step['target'], 'action' => $step['action'], 'after' => $step['after'],
                'budget_ms' => $step['budget_ms'], 'resend_ms' => $step['resend_ms'], 'success' => $step['success'],
            ]);
        }
        DB::afterCommit(static function () use ($operation): void {
            try {
                app(MachineBus::class)->publishStart($operation->id);
            } catch (Throwable $exception) {
                report($exception);
            }
        });

        return true;
    }
}
