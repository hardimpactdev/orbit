<?php

declare(strict_types=1);

namespace App\Actions\Fleet;

use App\Actions\Operations\StartOperationAction;
use App\Data\Fleet\DesiredCliReleaseData;
use App\Domain\Fleet\CliConvergePlan;
use App\Domain\Fleet\FleetReboot;
use App\Domain\Fleet\RustFleetRollout;
use App\Domain\Gateway\GatewayServingHost;
use App\Domain\Nodes\RoleName;
use App\Domain\Nodes\SwampNode;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;

/** Captures one fleet-wide intent for the planned Nodes; no probes or child Operations. */
final readonly class AdmitFleetRolloutAction
{
    public function __construct(private FleetRolloutPlanAction $plan, private CliConvergePlan $cli,
        private GatewayServingHost $gateway, private StartOperationAction $start, private AgentDelivery $delivery) {}

    /** @param list<int>|null $nodeIds  Planned Nodes to visit; all planned Nodes when null. */
    public function execute(?array $nodeIds = null): Operation
    {
        if (($replay = app(OperationIdempotency::class)->replay('fleet.rollout')) !== null) {
            return $replay;
        }

        return DB::transaction(fn (): Operation => $this->admit($nodeIds));
    }

    /** One observer publication in the release’s ordered pass. */
    public function forRelease(Node $node, string $commit, ?DesiredCliReleaseData $pin): Operation
    {
        return DB::transaction(fn (): Operation => $this->startRollout($commit, [$node], release: true, pin: $pin));
    }

    /** @param list<int>|null $nodeIds */
    private function admit(?array $nodeIds): Operation
    {
        if (FleetReboot::open() instanceof Operation) {
            throw new ResourceOperationException('fleet.rollout_busy', 'A fleet reboot pass is running.', 409);
        }
        $plan = $this->plan->execute();
        $root = $this->gateway->nodeId();
        if ($root === null || $plan['status'] !== 'ready' || ! isset($plan['commit'], $plan['targets'])) {
            throw new ResourceOperationException('fleet.rollout_not_ready', 'The serving release has no available fleet rollout.', 409);
        }
        $targets = $nodeIds === null ? $plan['targets'] : array_values(array_intersect($plan['targets'], $nodeIds));
        if ($targets === [] || ($nodeIds !== null && count($targets) !== count($nodeIds))) {
            throw new ResourceOperationException('fleet.rollout_not_ready', 'The requested Nodes need no rollout visit now.', 409);
        }

        return $this->startRollout($plan['commit'], array_values(Node::query()->with('roles')->whereKey($targets)->get()->sortBy(
            static fn (Node $node): int => (int) array_search($node->id, $targets, true),
        )->all()), manual: $nodeIds !== null);
    }

    /** @param list<Node> $targets */
    private function startRollout(string $commit, array $targets, bool $release = false, ?DesiredCliReleaseData $pin = null, bool $manual = false): Operation
    {
        $root = $this->gateway->nodeId();
        if ($root === null) {
            throw new ResourceOperationException('fleet.rollout_not_ready', 'The serving Gateway Node is unknown.', 409);
        }
        // Manual rollout, verified release delivery and fleet reboot all admit under the serving Node row.
        Node::query()->whereKey($root)->lockForUpdate()->firstOrFail();
        if (FleetReboot::open() instanceof Operation || self::open()) {
            throw new ResourceOperationException('fleet.rollout_busy', 'A fleet maintenance Operation is running.', 409);
        }
        $nodes = [];
        foreach ($targets as $node) {
            $agent = $this->delivery->artifacts()[AgentDelivery::key($node)] ?? null;
            if (! is_array($agent) || ! is_string($agent['url'] ?? null)) {
                throw new ResourceOperationException('agent.release_unavailable', 'The pinned agent has no published delivery.', 409);
            }
            $cli = $this->cli->fleetInput($node, observer: true, pin: $pin);
            if ($release && $node->id === $root && $cli['skip_reason'] === 'gateway') {
                $cli['skip_reason'] = 'cli_not_required';
            }
            $nodes[] = ['node_id' => $node->id, ...$cli,
                'agent' => ['url' => $agent['url'], 'sha256' => $agent['sha256'], 'version' => $this->delivery->reportedVersion($node)]];
        }

        // Its steps run on the Swamp Node and read and record this intent, so that Node owns it. One rollout runs at a time.
        $worker = app(RustFleetRollout::class);
        $ordinary = ! array_any($targets, static fn (Node $node): bool => $node->roles
            ->contains(static fn (NodeRole $role): bool => in_array($role->role, [RoleName::Gateway, RoleName::Swamp, RoleName::Vpn], true)));
        $steps = $manual && $ordinary ? $worker->plan($nodes) : null;
        $operation = $this->start->execute('fleet.rollout', 'fleet', $root, SwampNode::node()->id, [
            'commit' => $commit, 'nodes' => $nodes,
            'participant_node_ids' => array_values(array_unique([$root, SwampNode::id(), ...array_column($nodes, 'node_id')])),
        ], 'swamp', null, lockKey: $release
            ? OperationStore::lockKey('node', $targets[0]->id)
            : OperationStore::lockKey('fleet_rollout', $root), start: $steps === null, workerPublication: $steps !== null);
        if ($steps !== null) {
            $worker->bind($operation, $steps);
        }

        return $operation;
    }

    public static function open(): bool
    {
        // The status index reaches the few open rows before the input JSON of the whole ledger is read.
        return Operation::query()->whereIn('status', OperationStatus::openValues())
            ->where(fn ($query) => $query->where('kind', 'fleet.rollout')->orWhere('input->_converge->intent->automatic', true))->exists();
    }
}
