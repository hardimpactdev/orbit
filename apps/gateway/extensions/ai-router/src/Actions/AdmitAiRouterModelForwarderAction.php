<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Actions;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Nodes\RoleName;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\AiRouter\Domain\AiRouterModelForwarder;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;
use Orbit\Extensions\AiRouter\Domain\AiRouterTaskGuard;
use Orbit\Extensions\AiRouter\Domain\RustAiRouterModelForwarderAdmission;
use Orbit\Extensions\AiRouter\Domain\RustAiRouterModelForwarderApply;

/**
 * Records the intent of a container model forwarder on an agent Node (docs/cli/ai-router/model-forwarder.mmd): the guard with the Node's
 * WireGuard address added to its sources, or removed, then the forwarder's Caddyfile and UFW rule. Only the guard phase gets the keys;
 * the forwarder gets none. The run is a guard run too, so it carries the guard's intent at the top and takes the guard's lock.
 */
final readonly class AdmitAiRouterModelForwarderAction
{
    public function __construct(private AiRouterState $state, private AiRouterTaskGuard $guard, private AiRouterModelForwarder $forwarder,
        private SwampSshExecutionInput $ssh, private StartOperationAction $start, private NodeAccessAuthorizer $access) {}

    public function execute(Node $node, ?string $bridge, ?string $address, bool $remove = false, ?string $triggeredBy = null, ?string $requestId = null): Operation
    {
        return $this->apply($node, $bridge, $address, $remove, $triggeredBy, $requestId);
    }

    /**
     * Reapply one installed forwarder whose Gateway routes changed.
     *
     * @param  list<int>  $failedNodeIds
     */
    public function ifChanged(Node $router, string $triggeredBy, array $failedNodeIds): ?Operation
    {
        if ($this->changed($router, $failedNodeIds) === null) {
            return null;
        }
        $secrets = $this->guard->executionSecrets($router);

        // Recheck the applied state in the writer that takes the guard's lock, after the vault copies are ready.
        return DB::transaction(function () use ($router, $triggeredBy, $failedNodeIds, $secrets): ?Operation {
            $changed = $this->changed($router, $failedNodeIds);

            return $changed === null ? null : $this->apply($changed['node'], $changed['bridge'], $changed['address'], false, $triggeredBy, null, $secrets);
        });
    }

    /**
     * @param  list<int>  $failedNodeIds
     * @return array{node: Node, bridge: string, address: string, caddyfile: string}|null
     */
    private function changed(Node $router, array $failedNodeIds): ?array
    {
        $present = $this->guard->applied($router)
            ? array_diff_key($this->forwarder->present($router), array_fill_keys($failedNodeIds, true)) : [];
        if ($present === []) {
            return null;
        }
        $gateway = $this->gatewayAddress();
        $guard = $this->guard->origin($router);

        return array_find($present, fn (array $forwarder): bool => $forwarder['caddyfile'] !== $this->forwarder->caddyfile($forwarder['address'], $guard, $gateway));
    }

    /** @param array<string, mixed>|null $secrets */
    private function apply(Node $node, ?string $bridge, ?string $address, bool $remove, ?string $triggeredBy, ?string $requestId, ?array $secrets = null): Operation
    {
        $this->state->assertEnabled();
        $router = $this->guard->node() ?? throw new ResourceOperationException('ai_router.disabled', 'The ai-router has no Node.', 409);
        if ($node->status !== LifecycleStatus::Active || $node->platform !== 'linux') {
            throw new ResourceOperationException('ai_router.node_invalid', "Node [{$node->name}] is not an active Linux Node.", 422);
        }
        $this->guard->address($node);
        // The router's Node holds the real key; the swamp Node proves the guard's refusal; the vpn hub forwards every task VM's traffic
        // to the guard, which the forwarder's forward drop would cut.
        if ($node->id === $router->id || $node->roles()->whereIn('role', [RoleName::Swamp, RoleName::Vpn])->exists()) {
            throw new ResourceOperationException('ai_router.forwarder_refused',
                "Node [{$node->name}] holds the real key, proves the guard's refusal or forwards task VM traffic; it cannot run a forwarder.", 409);
        }
        // A forwarder run applies the guard; it must not bring back a guard that `ai-router:task-guard --remove` took off. A removal
        // while the guard is off runs only the forwarder half and leaves the guard off.
        $guard = $this->guard->applied($router);
        if (! $guard && ! $remove) {
            throw new ResourceOperationException('ai_router.guard_absent', 'The guard is not in place; run `ai-router:task-guard` first.', 409);
        }
        if ($remove) {
            ['bridge' => $bridge, 'address' => $address] = $this->forwarder->last($router, $node)
                ?? throw new ResourceOperationException('resource.not_found', "Node [{$node->name}] has no forwarder run.", 404);
        } elseif (! is_string($bridge) || preg_match('/\A[A-Za-z0-9][A-Za-z0-9_.-]{0,14}\z/', $bridge) !== 1
            || ! is_string($address) || filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false) {
            throw new ResourceOperationException('validation.failed', 'The forwarder needs the bridge name and its IPv4 address.', 422);
        }
        $gateway = $this->gatewayAddress();
        $others = array_values(array_filter($this->guard->forwarders($router), static fn (Node $other): bool => $other->id !== $node->id));
        $rule = $this->forwarder->rule($bridge, $address);
        $applied = [...$this->guard->intent($router, $remove ? $others : $this->byId([...$others, $node]), false), 'state' => $guard ? 'present' : 'absent'];

        $intent = [
            ...$applied,
            'forwarder' => [
                'ssh' => $this->ssh->forNode($node),
                'state' => $remove ? 'absent' : 'present',
                'bridge' => $bridge,
                'address' => $address,
                'origin' => $this->forwarder->origin($address),
                'guard_origin' => $this->guard->origin($router),
                'directory' => AiRouterModelForwarder::Directory,
                'unit' => AiRouterModelForwarder::Unit,
                'caddyfile' => $this->forwarder->caddyfile($address, $this->guard->origin($router), $gateway),
                'user' => AiRouterModelForwarder::User,
                'table' => AiRouterModelForwarder::Table,
                'table_unit' => AiRouterModelForwarder::TableUnit,
                'ruleset' => $this->forwarder->ruleset($this->guard->address($router), $bridge, $address),
                'firewall' => [
                    'desired' => $remove ? [] : [['ufw', ...array_slice($rule->arguments, 2)]],
                    'remove' => $remove ? [$rule->removalArguments()] : [],
                ],
            ],
        ];
        $digest = $this->guard->digest($applied);
        if (in_array(AiRouterModelForwarder::Kind, config()->array('orbit.rust_receipt_plans'), true)) {
            $candidate = match (true) {
                ! $remove => $this->applyRust($router, $node, $intent, $digest, $triggeredBy, $requestId),
                ! $guard => $this->retire($router, $node, $intent, $digest, $triggeredBy, $requestId),
                default => null,
            };
            if ($candidate !== null) {
                return $candidate;
            }
        }

        return $this->start->execute(AiRouterModelForwarder::Kind, 'node', $node->id, $router->id, [
            'intent' => $intent,
            'execution_secrets' => $secrets ?? $this->guard->executionSecrets($router),
            'guard_digest' => $digest,
        ], $triggeredBy, $requestId, lockKey: $this->guard->lock($router));
    }

    /** @param array<string,mixed> $intent */
    private function applyRust(Node $router, Node $node, array $intent, string $digest, ?string $triggeredBy, ?string $requestId): ?Operation
    {
        return DB::transaction(function () use ($router, $node, $intent, $digest, $triggeredBy, $requestId): ?Operation {
            if ($this->guard->node()?->id !== $router->id || ! $this->guard->applied($router)
                || $this->guard->forwarders($router) !== []) {
                return null;
            }
            $plan = app(RustAiRouterModelForwarderApply::class)->plan($router, $node, $intent);
            if ($plan === null) {
                return null;
            }
            $operation = $this->start->execute(AiRouterModelForwarder::Kind, 'node', $node->id, $router->id, [
                'intent' => $intent, 'guard_digest' => $digest, 'guard_from_digest' => $this->guard->appliedDigest($router),
            ], $triggeredBy, $requestId, lockKey: $this->guard->lock($router), start: false);
            app(RustReceiptPlan::class)->bindAcrossNodes($operation, $plan['steps'], [$node->id, $plan['witness']]);

            return $operation;
        });
    }

    /** @param array<string,mixed> $intent */
    private function retire(Node $router, Node $node, array $intent, string $digest, ?string $triggeredBy, ?string $requestId): ?Operation
    {
        return DB::transaction(function () use ($router, $node, $intent, $digest, $triggeredBy, $requestId): ?Operation {
            if ($this->guard->node()?->id !== $router->id || $this->guard->applied($router)
                || $this->forwarder->last($router, $node) !== ['bridge' => data_get($intent, 'forwarder.bridge'), 'address' => data_get($intent, 'forwarder.address')]) {
                return null;
            }
            $steps = app(RustAiRouterModelForwarderAdmission::class)->plan($router, $node, $intent);
            if ($steps === null) {
                return null;
            }
            $operation = $this->start->execute(AiRouterModelForwarder::Kind, 'node', $node->id, $router->id, [
                'intent' => $intent, 'guard_digest' => $digest,
            ], $triggeredBy, $requestId, lockKey: $this->guard->lock($router), start: false);
            app(RustReceiptPlan::class)->bindAcrossNodes($operation, $steps, [$node->id]);

            return $operation;
        });
    }

    /** The forwarder's Orbit routes go to the active Gateway's WireGuard address (/reference/ai-router#orbit-routes-for-task-copies). */
    private function gatewayAddress(): string
    {
        $gateway = Node::query()->whereKey($this->access->activeGatewayId())->value('wireguard_ip');
        if (! is_string($gateway) || filter_var($gateway, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false) {
            throw new ResourceOperationException('ai_router.gateway_unaddressed', 'The active Gateway has no WireGuard address for the forwarder\'s Orbit routes.', 409);
        }

        return $gateway;
    }

    /**
     * In the order of every other guard run, so UFW and the managed rules list the allows alike.
     *
     * @param  list<Node>  $nodes
     * @return list<Node>
     */
    private function byId(array $nodes): array
    {
        usort($nodes, static fn (Node $a, Node $b): int => $a->id <=> $b->id);

        return $nodes;
    }
}
