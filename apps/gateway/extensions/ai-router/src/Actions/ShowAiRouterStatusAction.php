<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Actions;

use Illuminate\Support\Facades\Log;
use Orbit\Extensions\AiRouter\Data\AiRouterStatusData;
use Orbit\Extensions\AiRouter\Domain\AiRouterHostname;
use Orbit\Extensions\AiRouter\Domain\AiRouterSnapshotStore;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;
use Orbit\Extensions\AiRouter\Infrastructure\AiRouterRenameCutover;
use RuntimeException;

final readonly class ShowAiRouterStatusAction
{
    public function __construct(
        private AiRouterState $state,
        private AiRouterRenameCutover $cutover,
        private AiRouterSnapshotStore $snapshots,
    ) {}

    public function execute(): AiRouterStatusData
    {
        $pending = $this->cutover->pending();

        return new AiRouterStatusData(
            $this->state->enabled(),
            $this->state->nodeId(),
            $this->state->cacheConnection(),
            $pending ? null : $this->collectedAt(),
            AiRouterHostname::Value,
            $pending,
        );
    }

    /** The last collection time; a shared Valkey that cannot be read answers none, so the status still reads. */
    private function collectedAt(): ?string
    {
        try {
            return $this->snapshots->snapshot()?->collectedAt;
        } catch (RuntimeException $exception) {
            Log::warning('ai-router status read no snapshot: the shared cache could not be read.', ['exception' => $exception->getMessage()]);

            return null;
        }
    }
}
