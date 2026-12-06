<?php

declare(strict_types=1);

namespace Orbit\Sdk\Requests\Analytics;

use Orbit\Sdk\GatewayRequest;
use Orbit\Sdk\Responses\Analytics\AnalyticsCredentialsResponse;
use Saloon\Contracts\Body\HasBody;
use Saloon\Enums\Method;
use Saloon\Http\Response;
use Saloon\Traits\Body\HasJsonBody;
use SensitiveParameter;

/** Adds or replaces the supplied Plausible credentials. */
final class SetAnalyticsCredentialsRequest extends GatewayRequest implements HasBody
{
    use HasJsonBody;

    #[\Override]
    protected Method $method = Method::PUT;

    public function __construct(
        #[SensitiveParameter]
        private readonly ?string $apiKey = null,
        #[SensitiveParameter]
        private readonly ?string $managementEmail = null,
        #[SensitiveParameter]
        private readonly ?string $managementPassword = null,
        private readonly ?string $pluginsDomain = null,
        #[SensitiveParameter]
        private readonly ?string $pluginsToken = null,
    ) {}

    public function resolveEndpoint(): string
    {
        return '/api/v1/analytics/credentials';
    }

    public function createDtoFromResponse(#[SensitiveParameter] Response $response): AnalyticsCredentialsResponse
    {
        return AnalyticsCredentialsResponse::fromGatewayData(
            $this->unwrapData($response),
            $this->successRequestId($response),
        );
    }

    /** @return array{api_key?: string, management_email?: string, management_password?: string, plugins_domain?: string, plugins_token?: string} */
    protected function defaultBody(): array
    {
        return array_filter([
            'api_key' => $this->apiKey,
            'management_email' => $this->managementEmail,
            'management_password' => $this->managementPassword,
            'plugins_domain' => $this->pluginsDomain,
            'plugins_token' => $this->pluginsToken,
        ], static fn (?string $value): bool => $value !== null);
    }
}
