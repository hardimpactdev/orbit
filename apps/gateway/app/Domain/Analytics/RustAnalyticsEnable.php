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
use App\Domain\Routes\RouteEngineFlow;
use App\Domain\Routes\RoutePublication;
use App\Domain\Shared\LifecycleStatus;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Models\Route;
use App\Support\ValidatedData;
use Illuminate\Support\Arr;

final readonly class RustAnalyticsEnable
{
    public const string Kind = 'analytics.enable';

    public function __construct(private RustReceiptPlan $worker, private StartOperationAction $operations, private AnalyticsPublicationHold $hold) {}

    /** @param array<string,mixed> $input
     * @return array<string,mixed>|null
     */
    public function plan(Route $owner, Node $analytics, array $input): ?array
    {
        if (! in_array(self::Kind, config()->array('orbit.rust_receipt_plans'), true)
            || app(OperationIdempotency::class)->parent(self::Kind) !== null || OperationVersions::admit(self::Kind) !== 1
            || $owner->publication !== RoutePublication::Private || ! str_ends_with($owner->domain, '.orbit')
            || $input['hosts'] !== [AnalyticsTrackingHosts::defaultFor($owner->domain)] || $input['tracking_snapshot'] !== []) {
            return null;
        }
        $site = ValidatedData::object($input['site']);
        $native = ValidatedData::object($input['native_enable']);
        $nodes = ValidatedData::integerList($native['retire_nodes']);
        if ($site['goals'] !== [] || count($nodes) !== 1
            || $native['probes'] !== [] || $native['dns'] !== [] || $native['cleanup'] !== []) {
            return null;
        }
        if (Operation::query()->where('kind', 'analytics.disable')->where('target_type', 'instance')->where('target_id', $input['instance_id'])
            ->whereIn('status', OperationStatus::openValues())->exists()) {
            return null;
        }
        $tracked = ValidatedData::object($input['tracking']);
        if (ValidatedData::integerList($tracked['caddy_node_ids']) !== $nodes) {
            return null;
        }
        $router = Node::query()->find($nodes[0]);
        if (! $router instanceof Node || ! app(ManagedNodeEligibility::class)->allows($router)
            || ! $router->roles()->where('role', RoleName::Router)->where('status', LifecycleStatus::Active)->exists()
            || ! is_string($router->wireguard_ip) || ! is_string($analytics->wireguard_ip)
            || ! $this->worker->available(self::Kind, $router->id, ['account.read', 'file.read', 'file.ensure', 'tls.ensure_csr', 'ca.trust.ensure', 'config.apply'],
                [RouteEngineFlow::CsrFeature, 'config.caddy_staged_publication'])) {
            return null;
        }

        return [
            ...ValidatedData::object($native['retire']), 'ingress' => [], 'ingress_ports' => [], 'awake' => [], 'dns' => [], 'probes' => [],
            'analytics_site' => [...$site, 'address' => $analytics->wireguard_ip],
            'analytics_probe' => ['domain' => AnalyticsTrackingHosts::defaultFor($owner->domain), 'address' => $router->wireguard_ip],
        ];
    }

    /** @param array<string,mixed> $input
     * @param  array<string,mixed>  $plan
     */
    public function admit(Instance $instance, int $nodeId, array $input, array $plan): Operation
    {
        $operation = $this->operations->execute(self::Kind, 'instance', $instance->id, $nodeId,
            [...Arr::except($input, ['execution_secrets']), 'analytics_publication' => $plan],
            'operator', request()->attributes->getString('orbit.request_id'), lockKey: self::fence($instance->id), start: false);
        if ($operation->wasRecentlyCreated) {
            $this->hold->acquire($operation);
            $this->worker->bindAnalyticsPublication($operation);
        }

        return $operation;
    }

    public static function fence(int $instance): string
    {
        return OperationStore::lockKey('instance_analytics', $instance);
    }
}
