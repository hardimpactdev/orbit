<?php

declare(strict_types=1);

namespace App\Actions\Fleet;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Fleet\CliConvergePlan;
use App\Domain\Fleet\FleetRolloutMembership;
use App\Domain\Fleet\RustFleetCliConverge;
use App\Domain\Gateway\GatewayServingHost;
use App\Domain\Nodes\SwampNode;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

/** One native root, whether convergence targets one Node or the whole fleet. */
final readonly class AdmitFleetCliAction
{
    public function __construct(private StartOperationAction $start, private CliConvergePlan $plan,
        private FleetRolloutMembership $membership, private GatewayServingHost $gateway) {}

    public function execute(Node $node, ?string $triggeredBy = null, ?string $requestId = null): Operation
    {
        return $this->admit([$node], $node->id, $triggeredBy, $requestId);
    }

    /** @param list<int>|null $nodeIds */
    public function fleet(?array $nodeIds = null): Operation
    {
        $root = $this->gateway->nodeId();
        if ($root === null) {
            throw new ResourceOperationException('fleet.cli_plan_failed', 'The serving Gateway has no recorded Node.', 409);
        }
        $nodes = array_values(array_filter($this->membership->members(), static fn (Node $node): bool => $nodeIds === null || in_array($node->id, $nodeIds, true)));
        if ($nodeIds !== null && count($nodes) !== count($nodeIds)) {
            throw new ResourceOperationException('fleet.cli_target_excluded', 'The requested Nodes are not eligible fleet members.', 422);
        }

        return DB::transaction(fn (): Operation => $this->admit($nodes, $root, 'swamp', null, manual: true));
    }

    /** @param list<Node> $nodes */
    private function admit(array $nodes, int $root, ?string $triggeredBy, ?string $requestId, bool $manual = false): Operation
    {
        $members = array_map(fn (Node $node): array => ['node_id' => $node->id, ...$this->plan->fleetInput($node), 'agent' => null], $nodes);
        $worker = app(RustFleetCliConverge::class);
        $steps = $manual ? $worker->plan($members) : null;
        // Its steps run on the Swamp Node and read and record this intent, so that Node owns it.
        $operation = $this->start->execute('fleet.cli_converge', 'fleet', $root, SwampNode::node()->id, [
            'nodes' => $members,
            'participant_node_ids' => array_values(array_unique([$root, SwampNode::id(), ...array_map(static fn (Node $node): int => $node->id, $nodes)])),
        ], $triggeredBy, $requestId, lockKey: $steps === null ? null : 'fleet_cli_converge:'.Str::uuid(),
            start: $steps === null, workerPublication: $steps !== null);
        if ($steps !== null) {
            $worker->bind($operation, $steps);
        }

        return $operation;
    }
}
