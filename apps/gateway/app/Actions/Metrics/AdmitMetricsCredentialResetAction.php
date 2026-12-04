<?php

declare(strict_types=1);

namespace App\Actions\Metrics;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Engine\RustLocalOperation;
use App\Domain\Metrics\MetricsGatewayResolver;
use App\Domain\Metrics\MetricsMutationFence;
use App\Domain\Nodes\ManagedNodeEligibility;
use App\Domain\Nodes\RoleName;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationVersions;
use App\Domain\Operations\RustGatewayRouting;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustEngineWorker;
use App\Infrastructure\Metrics\NativeMetricsCredentialManager;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Models\Node;
use App\Models\NodeRole;
use App\Models\Operation;
use App\Models\Setting;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Str;

final readonly class AdmitMetricsCredentialResetAction
{
    public function execute(): Operation
    {
        $kind = RustLocalOperation::MetricsCredentialReset;
        if (($existing = app(OperationIdempotency::class)->replay($kind)) !== null) {
            return $existing;
        }
        $rust = request()->routeIs('metrics:credentials:reset')
            && in_array('metrics', RustGatewayRouting::enabledFamilies(), true)
            && ! RustGatewayRouting::excludes($kind)
            && app(RustEngineWorker::class)->supportsLocalPlan($kind);

        return DB::transaction(function () use ($kind, $rust): Operation {
            if (($existing = app(OperationIdempotency::class)->replay($kind)) !== null) {
                return $existing;
            }
            MetricsMutationFence::assertAvailable();
            $assignments = NodeRole::query()->where('role', RoleName::Metrics)->where('status', 'active')->with('node')->get();
            if ($assignments->count() !== 1) {
                throw new ResourceOperationException('metrics.assignment_missing', 'Credential reset requires one active Metrics assignment.', 409);
            }
            $node = $assignments->sole()->node;
            Node::query()->whereKey($node->id)->lockForUpdate()->firstOrFail();
            if ($node->status->value !== 'active' || $node->platform !== 'linux') {
                throw new ResourceOperationException('metrics.node_inactive', 'Reset requires its active Linux Metrics Node.', 409);
            }
            $gateway = app(MetricsGatewayResolver::class)->resolve();
            $settings = app(SettingRepository::class);
            $scope = new SettingScope(SettingScopeType::Node, $node->id);
            $active = $settings->get($scope, NativeMetricsCredentialManager::ActivePasswordKey);
            if (! is_string($active) || $active === '') {
                throw new ResourceOperationException('metrics.credentials_missing', 'The stored Grafana credential is missing.', 409);
            }
            $pending = $settings->get($scope, NativeMetricsCredentialManager::PendingPasswordKey);
            if (! is_string($pending) || $pending === '') {
                $pending = Str::random(32);
                $settings->put($scope, NativeMetricsCredentialManager::PendingPasswordKey, $pending, SettingValueProtection::Secret);
            }

            $input = ['address' => $node->wireguard_ip, 'pending_fingerprint' => hash('sha256', $pending)];
            $requestId = request()->attributes->getString('orbit.request_id');
            if ($rust
                && app(OperationIdempotency::class)->parent($kind) === null && OperationVersions::admit($kind) === 1
                && app(ManagedNodeEligibility::class)->allows($node)
                && filter_var($gateway->wireguard_ip, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) !== false
                && filter_var($node->wireguard_ip, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) !== false
                && Setting::query()->where('scope_type', $scope->type)->where('scope_id', $scope->id)->where('is_secret', true)
                    ->whereIn('key', [NativeMetricsCredentialManager::ActivePasswordKey, NativeMetricsCredentialManager::PendingPasswordKey])->count() === 2) {
                return app(RustLocalOperation::class)->admit($kind, 'metrics', $node->id, $node->id, $input, $requestId,
                    $kind, ['source' => $gateway->wireguard_ip], lockKey: MetricsMutationFence::LockKey);
            }

            return app(StartOperationAction::class)->execute($kind, 'metrics', $node->id, $node->id,
                ['ssh_execution' => app(SwampSshExecutionInput::class)->forNode($node), ...$input],
                'operator', $requestId, lockKey: MetricsMutationFence::LockKey);
        });
    }
}
