<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Infrastructure;

use App\Domain\Extensions\ExtensionStore;
use App\Domain\GatewayReleases\GatewayReleaseCommit;
use App\Domain\GatewayReleases\GatewayReleaseFollowUp;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\GatewayRelease;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Carbon;
use Orbit\Extensions\AiRouter\Actions\AdmitAiRouterModelForwarderAction;
use Orbit\Extensions\AiRouter\Actions\AdmitAiRouterTaskGuardAction;
use Orbit\Extensions\AiRouter\Domain\AiRouterModelForwarder;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;
use Orbit\Extensions\AiRouter\Domain\AiRouterTaskGuard;

/**
 * The `ai_router_guard` phase of each serving release ([The guard follows its config](/reference/ai-router#the-guard-follows-its-config)):
 * reconciles the installed guard and forwarders with the serving release. Each operation takes the same guard lock, so the phase
 * waits for it to finish before admitting the next one.
 */
final readonly class AiRouterTaskGuardRelease implements GatewayReleaseFollowUp
{
    public const string Phase = 'ai_router_guard';

    /** How long a guard or forwarder run may hold the guard before the phase gives up for this release. */
    public const int BusyMinutes = 30;

    public function __construct(private ExtensionStore $extensions, private AiRouterState $state, private AiRouterTaskGuard $guard,
        private AdmitAiRouterTaskGuardAction $admit, private AdmitAiRouterModelForwarderAction $forwarders) {}

    public function phase(): string
    {
        return self::Phase;
    }

    public function advance(GatewayRelease $release, array $previous): array
    {
        if (! in_array($previous['status'] ?? null, [null, 'pending'], true)) {
            return $previous;
        }
        $failedNodeIds = ValidatedData::integerList($previous['failed_node_ids'] ?? []);
        $firstFailure = ValidatedData::object($previous['first_forwarder_failure'] ?? []);
        $completed = [];
        if (isset($previous['operation_id'])) {
            $operation = Operation::query()->findOrFail(ValidatedData::integer($previous['operation_id']));
            if (! $operation->status->terminal()) {
                return $previous;
            }
            if ($operation->status === OperationStatus::Succeeded) {
                $completed = ['operation_id' => $operation->id];
            } elseif ($operation->kind === AiRouterModelForwarder::Kind) {
                $failedNodeIds[] = $operation->target_id;
                $firstFailure = $firstFailure ?: ['operation_id' => $operation->id, 'error_code' => $operation->error_code ?? 'ai_router.forwarder_failed'];
            } else {
                $failure = $firstFailure ?: ['error_code' => $operation->error_code ?? 'ai_router.guard_failed'];

                return [...$previous, ...$failure, 'status' => 'failed'];
            }
        }

        $next = $this->admitNext($release, $previous, $failedNodeIds);
        if ($firstFailure === []) {
            return $next['status'] === 'current' ? [...$next, ...$completed] : $next;
        }
        $progress = ['failed_node_ids' => $failedNodeIds, 'first_forwarder_failure' => $firstFailure];

        return $next['status'] === 'pending' ? [...$next, ...$progress] : [...$next, ...$progress, ...$firstFailure, 'status' => 'failed'];
    }

    /**
     * @param  array<string, mixed>  $previous
     * @param  list<int>  $failedNodeIds
     * @return array<string, mixed>
     */
    private function admitNext(GatewayRelease $release, array $previous, array $failedNodeIds): array
    {
        $router = $this->guard->node();
        if (! $this->extensions->enabled('ai-router') || ! $this->state->enabled() || $router === null) {
            return ['status' => 'disabled'];
        }
        try {
            $trigger = 'release:'.GatewayReleaseCommit::id((string) $release->sha);
            // The applied state, the forwarder snapshot, the digest and the admission are one writer transaction under the guard's lock.
            $guard = $this->admit->ifChanged($router, $trigger);
            if ($guard['status'] !== 'current') {
                return $guard;
            }
            $forwarder = $this->forwarders->ifChanged($router, $trigger, $failedNodeIds);

            return $forwarder === null ? $guard : [...$guard, 'status' => 'pending', 'operation_id' => $forwarder->id];
        } catch (ResourceOperationException $refused) {
            if ($refused->errorCode !== 'operation.target_busy') {
                return ['status' => 'failed', 'error_code' => $refused->errorCode];
            }
            // A guard or forwarder run holds the guard: the next pass asks again, for a bounded wait.
            $since = ValidatedData::nullableString($previous['busy_since'] ?? null) ?? now()->toISOString();
            $expired = Carbon::parse($since)->addMinutes(self::BusyMinutes)->isPast();

            return ['status' => $expired ? 'failed' : 'pending', 'error_code' => $refused->errorCode, 'busy_since' => $since];
        }
    }
}
