<?php

declare(strict_types=1);

namespace Orbit\Sdk\Requests\Conn;

use Orbit\Sdk\GatewayRequest;
use Orbit\Sdk\Responses\Conn\ConnProfilePanelsResponse;
use Saloon\Enums\Method;
use Saloon\Http\Response;

final class ListConnProfilePanelsRequest extends GatewayRequest
{
    #[\Override]
    protected Method $method = Method::GET;

    public function __construct(private readonly int|string $profile) {}

    public function resolveEndpoint(): string
    {
        return '/api/v1/conn/profiles/'.rawurlencode((string) $this->profile).'/panels';
    }

    public function createDtoFromResponse(#[\SensitiveParameter] Response $response): ConnProfilePanelsResponse
    {
        return ConnProfilePanelsResponse::fromList($this->unwrapDataKeepingObjects($response), $this->successRequestId($response));
    }
}
