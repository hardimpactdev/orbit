<?php

declare(strict_types=1);

namespace Orbit\Sdk\Requests\Conn;

use Orbit\Sdk\GatewayRequest;
use Orbit\Sdk\Responses\Conn\ConnProfilePanelsResponse;
use Saloon\Contracts\Body\HasBody;
use Saloon\Enums\Method;
use Saloon\Http\Response;
use Saloon\Traits\Body\HasJsonBody;
use stdClass;

final class UpsertConnProfilePanelRequest extends GatewayRequest implements HasBody
{
    use HasJsonBody;

    #[\Override]
    protected Method $method = Method::PUT;

    public function __construct(private readonly int|string $profile, private readonly stdClass $item) {}

    public function resolveEndpoint(): string
    {
        return '/api/v1/conn/profiles/'.rawurlencode((string) $this->profile).'/panels';
    }

    public function createDtoFromResponse(#[\SensitiveParameter] Response $response): ConnProfilePanelsResponse
    {
        return ConnProfilePanelsResponse::fromSettings($this->unwrapDataKeepingObjects($response), $this->successRequestId($response));
    }

    /** @return array{item: stdClass} */
    protected function defaultBody(): array
    {
        return ['item' => $this->item];
    }
}
