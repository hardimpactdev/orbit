<?php

declare(strict_types=1);

namespace Orbit\Sdk\Requests\Conn;

use Orbit\Sdk\GatewayRequest;
use Orbit\Sdk\Responses\Conn\ConnProfilePanelsResponse;
use Saloon\Enums\Method;
use Saloon\Http\Response;

final class DeleteConnProfilePanelRequest extends GatewayRequest
{
    #[\Override]
    protected Method $method = Method::DELETE;

    public function __construct(private readonly int|string $profile, private readonly string $panelId) {}

    public function resolveEndpoint(): string
    {
        return '/api/v1/conn/profiles/'.rawurlencode((string) $this->profile).'/panels/'.rawurlencode($this->panelId);
    }

    public function createDtoFromResponse(#[\SensitiveParameter] Response $response): ConnProfilePanelsResponse
    {
        return ConnProfilePanelsResponse::fromSettings($this->unwrapDataKeepingObjects($response), $this->successRequestId($response));
    }
}
