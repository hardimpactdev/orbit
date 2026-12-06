<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Infrastructure;

use App\Domain\AppDev\PrivateDnsManager;
use App\Domain\Certificates\GatewayCertificateIssuer;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Caddy\Build\CaddySiteCertificates;
use App\Infrastructure\Caddy\Build\NodeCaddyBuildException;
use App\Infrastructure\Caddy\Build\NodeCaddyBuildPending;
use App\Infrastructure\Caddy\Build\NodeCaddyBuilds;
use App\Infrastructure\Nodes\AgentCaddyPackage;
use App\Models\Node;
use App\Models\Route;
use Illuminate\Support\Facades\Log;
use Orbit\Extensions\AiRouter\Domain\AiRouterPublicationManager;

final readonly class NativeAiRouterPublicationManager implements AiRouterPublicationManager
{
    public function __construct(
        private GatewayCertificateIssuer $certificates,
        private AiRouterCertificatePublisher $certificatePublisher,
        private NodeCaddyBuilds $builds,
        private PrivateDnsManager $dns,
        private AgentCaddyPackage $caddyPackage,
        private ?AiRouterRouteTakeover $takeover = null,
        private ?CaddySiteCertificates $siteCertificates = null,
    ) {}

    public function converge(Node $node, ?Route $takeover = null): void
    {
        $address = $this->address($node);
        $this->ensureCaddy($node);
        $certificate = $this->certificates->issue(AiRouterFootprint::Hostname, $address);
        $certificatePem = $this->read($certificate->certificatePath);
        $privateKeyPem = $this->read($certificate->privateKeyPath);
        if (! $this->certificatePublisher->publish($node, $certificatePem, $privateKeyPem)->succeeded()) {
            throw new ResourceOperationException('ai_router.certificate_publication_failed', "ai-router certificate publication failed on node [{$node->name}].", 422);
        }
        $this->certificateRecords()->record($node->id, AiRouterCaddySiteSource::CertificateSlug);

        // A pending publication renders the collector site from the stored state when it starts, so the steps after it run
        // regardless and the pending answer comes last: setup never stops half way on a busy Node.
        $pending = null;
        $routes = $takeover instanceof Route ? ($this->takeover ?? app(AiRouterRouteTakeover::class)) : null;

        try {
            $routes === null ? $this->build($node) : $routes->publish($takeover, $node, fn () => $this->build($node));
        } catch (ResourceOperationException $exception) {
            if ($exception->errorCode !== self::PendingCode) {
                throw $exception;
            }
            $pending = $exception;
        }

        $this->dns->converge($node);

        if ($routes !== null) {
            $this->removeTakeoverRoute($routes, $takeover, $pending);
        }

        if ($pending !== null) {
            throw $pending;
        }
    }

    /**
     * The Route is already withdrawn in stored state, so its removal runs also when the collector publication is pending. Its
     * own Caddy step may then be pending too: the removal keeps its checkpoint, and the next setup or `route:destroy` resumes it.
     */
    private function removeTakeoverRoute(AiRouterRouteTakeover $routes, Route $takeover, ?ResourceOperationException $pending): void
    {
        try {
            $routes->remove($takeover);
        } catch (ResourceOperationException $exception) {
            if ($pending === null || $exception->errorCode !== 'caddy.publication_pending') {
                throw $exception;
            }
            Log::info('ai-router takeover Route removal waits for a queued Caddy publication.', ['route_id' => $takeover->id, 'operation_id' => $exception->details['operation_id'] ?? null]);
        }
    }

    public function remove(Node $node): void
    {
        $this->address($node);
        // The extension is already disabled, so the build withdraws the collector site before its certificate. A pending build
        // stops here: the certificate may go only after the site is gone.
        $this->build($node);
        $this->certificatePublisher->remove($node);
        $this->certificateRecords()->forget($node->id, AiRouterCaddySiteSource::CertificateSlug);
        $this->dns->converge();
    }

    private function certificateRecords(): CaddySiteCertificates
    {
        return $this->siteCertificates ?? new CaddySiteCertificates;
    }

    /** The build renders the collector site from the stored extension state. */
    private function build(Node $node): void
    {
        try {
            $this->builds->build($node);
        } catch (NodeCaddyBuildPending $pending) {
            throw new ResourceOperationException(
                self::PendingCode,
                $pending->getMessage(),
                409,
                $pending,
                ['operation_id' => $pending->operationId],
            );
        } catch (NodeCaddyBuildException $exception) {
            throw new ResourceOperationException(
                'ai_router.caddy_publication_failed',
                $exception->getMessage(),
                422,
                $exception,
                $exception->details(),
            );
        }
    }

    private function ensureCaddy(Node $node): void
    {
        if (! $this->caddyPackage->install($node)->succeeded()) {
            throw new ResourceOperationException('ai_router.caddy_publication_failed', "The Caddy package step failed on node [{$node->name}].", 422);
        }
    }

    private function address(Node $node): string
    {
        $address = $node->wireguard_ip;

        if (! is_string($address) || filter_var($address, FILTER_VALIDATE_IP, FILTER_FLAG_IPV4) === false) {
            throw new ResourceOperationException(
                'ai_router.node_invalid',
                "Node [{$node->name}] has no valid WireGuard IPv4 address.",
                422,
            );
        }

        return $address;
    }

    private function read(string $path): string
    {
        $contents = file_get_contents($path);

        if ($contents === false) {
            throw new ResourceOperationException(
                'ai_router.certificate_read_failed',
                "Could not read the issued ai-router certificate at [{$path}].",
                422,
            );
        }

        return $contents;
    }
}
