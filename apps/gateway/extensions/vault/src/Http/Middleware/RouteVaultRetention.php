<?php

declare(strict_types=1);

namespace Orbit\Extensions\Vault\Http\Middleware;

use App\Domain\Integrations\IntegrationAvailability;
use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Operations\DirectOperation;
use App\Domain\Operations\OperationVersions;
use App\Domain\Operations\RustGatewayRouting;
use App\Domain\Shared\ResourceOperationException;
use App\Http\Middleware\RouteRustFamily;
use Closure;
use Illuminate\Http\Request;
use Orbit\Extensions\Vault\Domain\VaultException;
use Orbit\Extensions\Vault\Domain\VaultSettings;
use Orbit\Extensions\Vault\Http\Requests\DestroyVaultRequest;
use Symfony\Component\HttpFoundation\Response;

/** Runs after the public route's access checks and generic keyed replay. */
final readonly class RouteVaultRetention
{
    private const string Kind = 'vault.teardown';

    public function __construct(private VaultSettings $settings, private NodeAccessAuthorizer $nodes, private RouteRustFamily $rust) {}

    /** @param Closure(Request): Response $next */
    public function handle(Request $request, Closure $next): Response
    {
        $socket = RustGatewayRouting::socket('vault');
        if ($socket === '' || ! app(DestroyVaultRequest::class)->keepItems()) {
            return $next($request);
        }

        $revision = $this->settings->retentionRevision();
        $gateway = $version = null;
        if ($revision !== null) {
            $gateway = $this->nodes->activeGatewayId() ?? throw new VaultException('vault.gateway_missing', 'Vault needs one active Gateway Node.', 409);
            IntegrationAvailability::assertKind(self::Kind);
            $direct = app(DirectOperation::class);
            $direct->writer(self::Kind);
            $version = OperationVersions::admit(self::Kind);
            if ($direct->definition(self::Kind, $version) === null) {
                throw new ResourceOperationException('operation.version_unavailable', 'This Gateway does not have the pinned Operation handler.', 503);
            }
        }

        return $this->rust->forward($request, 'vault', $socket, [
            'keep_items' => true,
            'configuration_revision' => $revision,
            'gateway_id' => $gateway,
            'operation_version' => $version,
        ]);
    }
}
