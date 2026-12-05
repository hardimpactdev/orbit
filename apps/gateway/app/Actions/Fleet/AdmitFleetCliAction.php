<?php

declare(strict_types=1);

namespace App\Actions\Fleet;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Fleet\CliConvergePlan;
use App\Domain\Fleet\FleetRolloutMembership;
use App\Domain\Fleet\RustFleetCliConverge;
use App\Domain\Gateway\GatewayServingHost;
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

        if ($nodes === []) {
            throw new ResourceOperationException('fleet.cli_target_excluded', 'The fleet has no eligible member to converge.', 422);
        }

        return DB::transaction(fn (): Operation => $this->admit($nodes, $root));
    }

    /**
     * The Gateway engine runs the plan over NATS and each Node's executor; no Swamp workflow runs. A refusal from the
     * plan (`fleet.executor_unavailable`) comes before the Operation exists, so nothing is recorded.
     *
     * @param  list<Node>  $nodes
     */
    private function admit(array $nodes, int $root): Operation
    {
        $worker = app(RustFleetCliConverge::class);
        $members = $worker->admitted(array_map(fn (Node $node): array => ['node_id' => $node->id, ...$this->plan->input($node), 'agent' => null], $nodes));
        $steps = $worker->plan($members);
        $operation = $this->start->execute('fleet.cli_converge', 'fleet', $root, $root, [
            'nodes' => $members,
            'participant_node_ids' => array_values(array_unique([$root, ...array_map(static fn (Node $node): int => $node->id, $nodes)])),
        ], 'swamp', null, lockKey: 'fleet_cli_converge:'.Str::uuid(), start: false, workerPublication: true);
        $worker->bind($operation, $steps);

        return $operation;
    }
}
