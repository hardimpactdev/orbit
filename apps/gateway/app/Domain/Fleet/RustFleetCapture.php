<?php

declare(strict_types=1);

namespace App\Domain\Fleet;

use App\Actions\Fleet\AdmitFleetRolloutAction;
use App\Actions\Fleet\ContinueReleaseFleetAction;
use App\Actions\Fleet\FleetRolloutPlanAction;
use App\Domain\ConnServer\ConnServerRollout;
use App\Domain\Gateway\GatewayServingHost;
use App\Domain\Nodes\RoleName;
use App\Domain\Nodes\SwampNode;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationRunBudgets;
use App\Domain\Operations\OperationStatus;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\AgentCommands\AgentDelivery;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Logging\GatewayExceptionStatus;
use App\Models\GatewayRelease;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Database\Eloquent\ModelNotFoundException;
use Illuminate\Support\Facades\Config;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

/**
 * Private worker capture for Fleet maintenance admissions.
 * Never commits Operations, emits broadcasts or dispatches jobs.
 */
final readonly class RustFleetCapture
{
    public function __construct(
        private FleetRolloutPlanAction $rolloutPlan,
        private CliConvergePlan $cli,
        private FleetRolloutMembership $membership,
        private FleetReboot $reboot,
        private GatewayServingHost $gateway,
        private AgentDelivery $delivery,
        private ConnServerRollout $connServer,
    ) {}

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    public function capture(array $request): array
    {
        $action = ValidatedData::string($request['action'] ?? '');

        try {
            return match ($action) {
                'rollout' => $this->captureRollout($request),
                'reboot' => $this->captureReboot($request),
                'cli' => $this->captureCli($request),
                'conn_server' => $this->captureConnServer($request),
                default => $this->error(400, 'operation.admission_invalid', 'The worker admission request is invalid.', []),
            };
        } catch (ModelNotFoundException) {
            return $this->error(404, 'http.404', 'Resource not found.', []);
        } catch (ResourceOperationException $exception) {
            return $this->error(
                GatewayExceptionStatus::for($exception),
                $exception->errorCode,
                $exception->getMessage(),
                $exception->details,
            );
        }
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureRollout(array $request): array
    {
        $nodeIds = is_array($request['node_ids'] ?? null) ? ValidatedData::integerList($request['node_ids']) : null;
        if (FleetReboot::open() instanceof Operation) {
            throw new ResourceOperationException('fleet.rollout_busy', 'A fleet reboot pass is running.', 409);
        }
        $plan = $this->rolloutPlan->execute();
        $root = $this->gateway->nodeId();
        if ($root === null || $plan['status'] !== 'ready' || ! isset($plan['commit'], $plan['targets'])) {
            throw new ResourceOperationException('fleet.rollout_not_ready', 'The serving release has no available fleet rollout.', 409);
        }
        $targets = $nodeIds === null ? $plan['targets'] : array_values(array_intersect($plan['targets'], $nodeIds));
        if ($targets === [] || ($nodeIds !== null && count($targets) !== count($nodeIds))) {
            throw new ResourceOperationException('fleet.rollout_not_ready', 'The requested Nodes need no rollout visit now.', 409);
        }
        if (AdmitFleetRolloutAction::open()) {
            throw new ResourceOperationException('fleet.rollout_busy', 'A fleet maintenance Operation is running.', 409);
        }

        $targetModels = array_values(Node::query()->with('roles')->whereKey($targets)->get()->sortBy(
            static fn (Node $node): int => (int) array_search($node->id, $targets, true),
        )->all());
        $nodes = [];
        foreach ($targetModels as $node) {
            $agent = $this->delivery->artifacts()[AgentDelivery::key($node)] ?? null;
            if (! is_array($agent) || ! is_string($agent['url'] ?? null)) {
                throw new ResourceOperationException('agent.release_unavailable', 'The pinned agent has no published delivery.', 409);
            }
            $cli = $this->cli->fleetInput($node, observer: true);
            $nodes[] = [
                'node_id' => $node->id,
                ...$cli,
                'agent' => ['url' => $agent['url'], 'sha256' => $agent['sha256'], 'version' => $this->delivery->reportedVersion($node)],
            ];
        }

        $manual = $nodeIds !== null;
        $ordinary = ! array_any($targetModels, static fn (Node $node): bool => $node->roles
            ->contains(static fn (NodeRole $role): bool => in_array($role->role, [RoleName::Gateway, RoleName::Swamp, RoleName::Vpn], true)));
        $steps = $manual && $ordinary ? app(RustFleetRollout::class)->plan($nodes) : null;
        $swampId = SwampNode::node()->id;

        return [
            'ok' => true,
            'kind' => 'fleet.rollout',
            'target_type' => 'fleet',
            'target_id' => $root,
            'node_id' => $swampId,
            'lock_node_id' => $root,
            'lock_key' => OperationStore::lockKey('fleet_rollout', $root),
            'triggered_by' => 'swamp',
            'swamp_workflow' => 'operation-fleet-rollout',
            'input' => [
                'commit' => $plan['commit'],
                'nodes' => $nodes,
                'participant_node_ids' => array_values(array_unique([$root, SwampNode::id(), ...array_column($nodes, 'node_id')])),
            ],
            'rust_plan' => $steps === null ? null : RustReceiptPlan::stepRows($swampId, $steps),
            'publication_nodes' => $steps === null ? FleetPublicationLease::fleetNodes('fleet.rollout', $nodes) : [],
            'budget_seconds' => $steps === null ? null : OperationRunBudgets::executionSeconds('fleet.rollout', []),
            'instance_plan' => null,
            'record_result' => null,
            'existing_operation_id' => null,
            'stage_key' => null,
            'stage_fingerprint' => null,
            'continue_release_id' => null,
        ];
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureReboot(array $request): array
    {
        $nodeIds = is_array($request['node_ids'] ?? null) ? ValidatedData::integerList($request['node_ids']) : null;
        $root = $this->gateway->nodeId();
        if ($root === null || ! Config::boolean('fleet.reboot')) {
            throw new ResourceOperationException('fleet.reboot_not_ready', 'Fleet reboots are off on this Gateway.', 409);
        }
        if (FleetReboot::open() instanceof Operation) {
            throw new ResourceOperationException('fleet.reboot_busy', 'A fleet reboot pass is already running.', 409);
        }
        if (AdmitFleetRolloutAction::open()
            || GatewayRelease::query()->whereIn('outcome', [GatewayRelease::Running, GatewayRelease::Queued])->get()
                ->contains(static fn (GatewayRelease $record): bool => ! $record->awaitingPublication())) {
            throw new ResourceOperationException('fleet.reboot_waiting', 'A fleet rollout or a Gateway release runs; the pass waits for it.', 409);
        }
        $members = $this->reboot->members();
        if ($nodeIds !== null) {
            $members = array_values(array_filter($members, static fn (Node $node): bool => in_array($node->id, $nodeIds, true)));
            if (count($members) !== count(array_unique($nodeIds))) {
                throw new ResourceOperationException('fleet.reboot_not_ready', 'A requested Node is not a managed Linux Node.', 409);
            }
        }
        $nodes = [];
        $order = [];
        foreach ($members as $node) {
            $nodes[(string) $node->id] = $this->reboot->node($node);
            $order[] = $node->id;
        }
        if ($order === []) {
            throw new ResourceOperationException('fleet.reboot_not_ready', 'No managed Linux Node to visit.', 409);
        }

        $rust = $nodeIds !== null && app(RustFleetReboot::class)->available($members, $nodes);
        $swampId = SwampNode::node()->id;

        return [
            'ok' => true,
            'kind' => FleetReboot::Kind,
            'target_type' => 'fleet',
            'target_id' => $root,
            'node_id' => $swampId,
            'lock_node_id' => $root,
            'lock_key' => OperationStore::lockKey('fleet_reboot', $root),
            'triggered_by' => 'swamp',
            'swamp_workflow' => 'operation-fleet-reboot',
            'input' => [
                'intent' => [
                    'window' => [...FleetReboot::Window, 'enforced' => false],
                    'drain_seconds' => Config::integer('fleet.reboot_drain_seconds'),
                    'order' => $order,
                    'nodes' => $nodes,
                    'ci_repositories' => FleetReboot::ciRepositories(),
                ],
                'execution_secrets' => [],
                'participant_node_ids' => array_values(array_unique([$root, SwampNode::id(), ...$order])),
            ],
            'rust_plan' => null,
            'budget_seconds' => $rust ? OperationRunBudgets::executionSeconds(FleetReboot::Kind, []) : null,
            'instance_plan' => $rust ? 'fleet.reboot.held.r1' : null,
            'record_result' => null,
            'existing_operation_id' => null,
            'stage_key' => null,
            'stage_fingerprint' => null,
            'continue_release_id' => null,
        ];
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureCli(array $request): array
    {
        $nodeIds = is_array($request['node_ids'] ?? null) ? ValidatedData::integerList($request['node_ids']) : null;
        $root = $this->gateway->nodeId();
        if ($root === null) {
            throw new ResourceOperationException('fleet.cli_plan_failed', 'The serving Gateway has no recorded Node.', 409);
        }
        $nodes = array_values(array_filter(
            $this->membership->members(),
            static fn (Node $node): bool => $nodeIds === null || in_array($node->id, $nodeIds, true),
        ));
        if ($nodeIds !== null && count($nodes) !== count($nodeIds)) {
            throw new ResourceOperationException('fleet.cli_target_excluded', 'The requested Nodes are not eligible fleet members.', 422);
        }

        $members = array_map(fn (Node $node): array => ['node_id' => $node->id, ...$this->cli->fleetInput($node), 'agent' => null], $nodes);
        $steps = app(RustFleetCliConverge::class)->plan($members);
        $swampId = SwampNode::node()->id;

        return [
            'ok' => true,
            'kind' => 'fleet.cli_converge',
            'target_type' => 'fleet',
            'target_id' => $root,
            'node_id' => $swampId,
            'lock_node_id' => $root,
            'lock_key' => $steps === null ? null : 'fleet_cli_converge:'.Str::uuid(),
            'triggered_by' => 'swamp',
            'swamp_workflow' => 'operation-fleet-cli-converge',
            'input' => [
                'nodes' => $members,
                'participant_node_ids' => array_values(array_unique([$root, SwampNode::id(), ...array_map(static fn (Node $node): int => $node->id, $nodes)])),
            ],
            'rust_plan' => $steps === null ? null : RustReceiptPlan::stepRows($swampId, $steps),
            'publication_nodes' => $steps === null ? FleetPublicationLease::fleetNodes('fleet.cli_converge', $members) : [],
            'budget_seconds' => $steps === null ? null : OperationRunBudgets::executionSeconds('fleet.cli_converge', []),
            'instance_plan' => null,
            'record_result' => null,
            'existing_operation_id' => null,
            'stage_key' => null,
            'stage_fingerprint' => null,
            'continue_release_id' => null,
        ];
    }

    /**
     * @param  array<string, mixed>  $request
     * @return array<string, mixed>
     */
    private function captureConnServer(array $request): array
    {
        $dryRun = (bool) ($request['dry_run'] ?? false);
        $scope = ValidatedData::string($request['scope'] ?? '');
        $nodeIds = is_array($request['node_ids'] ?? null) ? ValidatedData::integerList($request['node_ids']) : null;
        $callerName = ValidatedData::nullableString($request['caller_name'] ?? null);
        $requestId = ValidatedData::nullableString($request['request_id'] ?? null);
        $version = ValidatedData::nullableString($request['version'] ?? null);
        $withdraw = (bool) ($request['withdraw'] ?? false);
        $canaryOperationId = isset($request['canary_operation_id']) ? ValidatedData::integer($request['canary_operation_id']) : null;
        $retryOperationId = isset($request['retry_operation_id']) ? ValidatedData::integer($request['retry_operation_id']) : null;

        DB::beginTransaction();
        try {
            $operation = app(OperationIdempotency::class)->suspended(
                fn (): Operation => $this->connServer->admit(
                    $dryRun,
                    $scope,
                    $nodeIds,
                    $callerName,
                    $requestId,
                    $version,
                    $withdraw,
                    $canaryOperationId,
                    $retryOperationId,
                ),
            );

            $continueReleaseId = null;
            if (isset($operation->input['retry_operation_id'])
                && in_array($operation->input['release_stage'] ?? null, ['check', 'canary'], true)
                && ($release = app(ContinueReleaseFleetAction::class)->current()) !== null) {
                $continueReleaseId = $release->id;
            }

            if (! $operation->wasRecentlyCreated) {
                return [
                    'ok' => true,
                    'kind' => ConnServerRollout::Kind,
                    'target_type' => $operation->target_type,
                    'target_id' => $operation->target_id,
                    'node_id' => $operation->node_id,
                    'lock_node_id' => $operation->node_id,
                    'lock_key' => null,
                    'triggered_by' => $operation->triggered_by,
                    'swamp_workflow' => 'operation-fleet-conn-server-rollout',
                    'input' => $operation->input,
                    'rust_plan' => null,
                    'instance_plan' => null,
                    'record_result' => null,
                    'existing_operation_id' => $operation->id,
                    'stage_key' => null,
                    'stage_fingerprint' => null,
                    'continue_release_id' => $continueReleaseId,
                ];
            }

            $engineSteps = data_get($operation->state, 'engine.receipt_plan.steps');

            return [
                'ok' => true,
                'kind' => $operation->kind,
                'target_type' => $operation->target_type,
                'target_id' => $operation->target_id,
                'node_id' => $operation->node_id,
                'lock_node_id' => $operation->node_id,
                'lock_key' => $operation->lock_key,
                'triggered_by' => $operation->triggered_by,
                'swamp_workflow' => 'operation-fleet-conn-server-rollout',
                'input' => $operation->input,
                'rust_plan' => is_array($engineSteps) ? RustReceiptPlan::stepRows($operation->node_id, array_map(ValidatedData::object(...), ValidatedData::object($engineSteps))) : null,
                'budget_seconds' => data_get($operation->state, 'engine.budget_seconds'),
                'instance_plan' => null,
                'record_result' => $operation->status === OperationStatus::Succeeded ? $operation->result : null,
                'existing_operation_id' => null,
                'stage_key' => $operation->idempotency_key,
                'stage_fingerprint' => $operation->idempotency_fingerprint,
                'continue_release_id' => $continueReleaseId,
            ];
        } finally {
            DB::rollBack();
        }
    }

    /**
     * @param  array<string, mixed>  $details
     * @return array{error: array{status: int, code: string, message: string, details: array<string, mixed>}}
     */
    private function error(int $status, string $code, string $message, array $details): array
    {
        return [
            'error' => [
                'status' => $status,
                'code' => $code,
                'message' => $message,
                'details' => $details,
            ],
        ];
    }
}
