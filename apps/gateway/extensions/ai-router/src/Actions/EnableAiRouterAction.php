<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Actions;

use App\Domain\Shared\ResourceOperationException;
use Orbit\Extensions\AiRouter\Data\AiRouterStatusData;
use Orbit\Extensions\AiRouter\Data\EnableAiRouterData;
use Orbit\Extensions\AiRouter\Domain\AiRouterCollectorEnvironment;
use Orbit\Extensions\AiRouter\Domain\AiRouterHostname;
use Orbit\Extensions\AiRouter\Domain\AiRouterHostnameRoute;
use Orbit\Extensions\AiRouter\Domain\AiRouterLifecycleLock;
use Orbit\Extensions\AiRouter\Domain\AiRouterPlacement;
use Orbit\Extensions\AiRouter\Domain\AiRouterPublicationManager;
use Orbit\Extensions\AiRouter\Domain\AiRouterRuntimeLifecycle;
use Orbit\Extensions\AiRouter\Domain\AiRouterSnapshotStore;
use Orbit\Extensions\AiRouter\Domain\AiRouterState;
use Orbit\Extensions\AiRouter\Infrastructure\AiRouterRenameCutover;
use SensitiveParameter;

final readonly class EnableAiRouterAction
{
    /**
     * Publication failures that come before or at the Caddy publication, which changed nothing on the Node. A pending
     * publication (`ai_router.caddy_publication_pending`) may still land, so it keeps the new state.
     */
    private const array UnpublishedCodes = ['ai_router.node_invalid', 'ai_router.caddy_publication_failed',
        'ai_router.certificate_read_failed', 'ai_router.certificate_publication_failed'];

    public function __construct(
        private AiRouterLifecycleLock $lifecycle,
        private AiRouterRenameCutover $cutover,
        private AiRouterPlacement $placement,
        private AiRouterState $state,
        private AiRouterRuntimeLifecycle $runtime,
        private AiRouterPublicationManager $publication,
        private AiRouterSnapshotStore $snapshots,
        private AiRouterCollectorEnvironment $environment,
        private AiRouterHostnameRoute $hostnameRoute = new AiRouterHostnameRoute,
    ) {}

    public function execute(#[SensitiveParameter] EnableAiRouterData $data): AiRouterStatusData
    {
        return $this->lifecycle->run(fn (): AiRouterStatusData => $this->setup($data));
    }

    private function setup(#[SensitiveParameter] EnableAiRouterData $data): AiRouterStatusData
    {
        $this->cutover->assertComplete();

        $node = $this->placement->node($data->nodeId);
        $connection = $this->placement->connection($data->cacheConnection);
        $takeover = $this->hostnameRoute->takeoverCandidate($node);
        $readToken = $this->state->readToken() ?? bin2hex(random_bytes(24));
        $controlToken = $this->state->controlToken() ?? bin2hex(random_bytes(24));
        // The collector site renders from the stored state, so it is written before the publish and put back when the
        // publish did not happen: setup never leaves ai-router enabled without its route.
        $previous = $this->state->capture();
        $this->state->enable(
            $node->id,
            $data->cacheConnection,
            rtrim($data->routerUrl, '/'),
            $data->managementKey,
            $readToken,
            $controlToken,
            $data->clientKey,
        );
        // Publish first: a takeover moves the name onto the collector site, which waits for the collector while
        // the runtime converge restarts it. The Route's site would fail those requests instead.
        // A pending publication lands from the stored state, so the collector converges regardless and the pending answer
        // comes last.
        $pending = null;
        try {
            $this->publication->converge($node, takeover: $takeover);
        } catch (ResourceOperationException $exception) {
            if (in_array($exception->errorCode, self::UnpublishedCodes, true)) {
                $this->state->restore($previous);
            }
            if ($exception->errorCode !== AiRouterPublicationManager::PendingCode) {
                throw $exception;
            }
            $pending = $exception;
        }
        $this->runtime->converge($node, $this->environment->build($connection));

        if ($pending !== null) {
            throw $pending;
        }

        return new AiRouterStatusData(
            true,
            $node->id,
            $data->cacheConnection,
            $this->snapshots->lastCollectedAt(),
            AiRouterHostname::Value,
        );
    }
}
