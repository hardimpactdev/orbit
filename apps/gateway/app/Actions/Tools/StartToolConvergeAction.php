<?php

declare(strict_types=1);

namespace App\Actions\Tools;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Domain\Tools\AptRepositoryOutcomes;
use App\Domain\Tools\RustAptToolAdmission;
use App\Domain\Tools\ToolConvergeIntent;
use App\Domain\Tools\ToolManagerName;
use App\Domain\Tools\ToolNodeEligibility;
use App\Domain\Tools\ToolOperation;
use App\Domain\Tools\ToolStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Tool;
use Illuminate\Database\Eloquent\Collection;
use Illuminate\Support\Facades\DB;

final readonly class StartToolConvergeAction
{
    public function __construct(private ToolConvergeIntent $intent, private ToolNodeEligibility $eligibility,
        private SwampSshExecutionInput $ssh, private StartOperationAction $start, private OperationIdempotency $idempotency,
        private StartToolOperationAction $tools) {}

    /** @param list<int>|null $toolIds */
    public function execute(Node $node, string $requestId, ?array $toolIds = null): Operation
    {
        if (($existing = $this->idempotency->replay('tool.converge')) !== null) {
            return $existing;
        }

        return DB::transaction(function () use ($node, $requestId, $toolIds): Operation {
            $node = Node::query()->lockForUpdate()->findOrFail($node->id);
            if ($node->status !== LifecycleStatus::Active || ! $this->eligibility->allows($node)) {
                throw new ResourceOperationException('tool.node_unmanaged', 'Tool convergence requires an active, SSH-managed Node.', 409);
            }
            // A selection names shared-phase Tools and release Tools; the shared phase validates its own part, and every ID must be one or the other.
            $releaseIds = $this->releaseTools($node, $toolIds)->modelKeys();
            $tools = $this->intent->capture($node, ids: $toolIds === null ? null : array_values(array_diff($toolIds, $releaseIds)));
            if ($tools === []) {
                $releases = $this->idempotency->suspended(fn (): array => $this->releases($node, $toolIds));

                return $this->start->record('tool.converge', 'node_tools', $node->id, $node->id, ['tools' => []],
                    ['changed' => 0, 'tools' => [], 'outcome' => $releases === [] ? 'unchanged' : 'applied', 'release_operations' => $releases, 'cleanup_complete' => true], 'operator', $requestId);
            }
            // The repositories the Tools reference are published first, as their own add.
            $repositories = $this->intent->repositories($tools);
            $held = ToolConvergeIntent::scopes([...$tools, ...($repositories === [] ? [] : [['manager' => 'apt']])]);
            $this->intent->assertIdle($node->id, $held);
            // Release Tools go to their own phase only once the request is valid; the receipt names the runs it started.
            $releases = $this->idempotency->suspended(fn (): array => $this->releases($node, $toolIds));
            $scopes = implode('+', $held);
            $seconds = ToolConvergeIntent::phaseSeconds(count($tools));
            $intent = ['node_id' => $node->id, 'user' => $node->user, 'tools' => $tools, 'repositories' => $repositories, 'tools_seconds' => $seconds, 'ssh' => $this->ssh->forNode($node)];

            $steps = $toolIds !== null && $releaseIds === [] && $repositories === []
                ? app(RustAptToolAdmission::class)->converge($node->id, $tools) : null;
            $operation = $this->start->execute('tool.converge', 'node_tools', $node->id, $node->id, ['intent' => $intent, 'run_budget_seconds' => $seconds + 200, 'release_operations' => $releases],
                'operator', $requestId, lockKey: "node_tools:{$node->id}:converge:{$scopes}", start: $steps === null);
            if ($steps !== null) {
                app(RustReceiptPlan::class)->bind($operation, $steps);
            }
            if ($operation->wasRecentlyCreated) {
                ToolConvergeIntent::admitDesired($tools);
                AptRepositoryOutcomes::claim(array_column($repositories, 'id'), $operation->id);
            }

            return $operation;
        });
    }

    /**
     * A release Tool converges through its own phase, not the shared one (docs/decisions/0274-provision-routed-agent-clients-on-agent-nodes.md#release-tool-manager):
     * one that failed its install or update runs it again, and one that links another version than it desires is updated. One
     * release run holds the Node's release lock at a time, so a busy one waits for the next converge.
     *
     * @param  list<int>|null  $toolIds
     * @return list<int> the release runs it started
     */
    private function releases(Node $node, ?array $toolIds): array
    {
        $started = [];
        foreach ($this->releaseTools($node, $toolIds) as $tool) {
            $verb = match (true) {
                $tool->status === ToolStatus::Failed && in_array($tool->failed_operation, [ToolOperation::Install, ToolOperation::Update], true) => $tool->failed_operation->value,
                $tool->status === ToolStatus::Installed && $tool->installed_version !== $tool->desired_version => 'update',
                default => null,
            };
            if ($verb === null) {
                continue;
            }
            try {
                $started[] = $this->tools->execute($verb, $node->id, ToolManagerName::Release->value, $tool->package, null, $tool)->id;
            } catch (ResourceOperationException $busy) {
                if ($busy->errorCode !== 'operation.target_busy') {
                    throw $busy;
                }
            }
        }

        return $started;
    }

    /**
     * @param  list<int>|null  $toolIds
     * @return Collection<int, Tool>
     */
    private function releaseTools(Node $node, ?array $toolIds): Collection
    {
        return Tool::query()->where('node_id', $node->id)->whereRelation('manager', 'name', ToolManagerName::Release->value)
            ->when($toolIds !== null, static fn ($query) => $query->whereKey($toolIds))->orderBy('id')->get()->reject(static fn (Tool $tool): bool => $tool->withdrawn())->values();
    }
}
