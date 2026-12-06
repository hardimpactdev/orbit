<?php

declare(strict_types=1);

namespace Orbit\Extensions\AiRouter\Domain;

use App\Domain\Processes\ProcessOwnershipClaim;
use App\Domain\Settings\SettingRepository;
use App\Domain\Settings\SettingScope;
use App\Domain\Settings\SettingScopeType;
use App\Domain\Settings\SettingValueProtection;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Node;
use Illuminate\Support\Facades\DB;
use SensitiveParameter;

final readonly class AiRouterState
{
    private const array Keys = [AiRouterSettings::Enabled, AiRouterSettings::NodeId, AiRouterSettings::CacheConnection, AiRouterSettings::RouterUrl,
        AiRouterSettings::ManagementKey, AiRouterSettings::ReadToken, AiRouterSettings::ControlToken, AiRouterSettings::ClientKey];

    private const array Secrets = [AiRouterSettings::ManagementKey, AiRouterSettings::ReadToken, AiRouterSettings::ControlToken, AiRouterSettings::ClientKey];

    public function __construct(
        private SettingRepository $settings,
    ) {}

    public function enabled(): bool
    {
        return $this->settings->get($this->scope(), AiRouterSettings::Enabled) === '1';
    }

    public function assertEnabled(): void
    {
        if (! $this->enabled()) {
            throw new ResourceOperationException(
                'ai_router.disabled',
                'The ai-router extension is disabled.',
                409,
            );
        }
    }

    public function nodeId(): ?int
    {
        $value = $this->settings->get($this->scope(), AiRouterSettings::NodeId);

        return is_string($value) && ctype_digit($value) ? (int) $value : null;
    }

    public function cacheConnection(): ?string
    {
        return $this->settings->get($this->scope(), AiRouterSettings::CacheConnection);
    }

    public function routerUrl(): ?string
    {
        return $this->settings->get($this->scope(), AiRouterSettings::RouterUrl);
    }

    /**
     * The router's origin as Nodes and the Gateway reach it: the scheme, host and port of its recorded URL, with no path. Setup may
     * record a URL local to the collector, such as `http://127.0.0.1:8317`; a loopback host becomes the router Node's WireGuard address.
     */
    public function reachableOrigin(): string
    {
        $url = $this->routerUrl();
        $parts = is_string($url) ? parse_url($url) : false;
        if (! is_array($parts) || ! isset($parts['scheme'], $parts['host'])) {
            throw new ResourceOperationException('ai_router.disabled', 'Set up the ai-router extension with ai-router:setup first.', 409);
        }
        // An IPv6 literal keeps its brackets: the authority needs them before a port.
        $host = $parts['host'];
        $bare = trim($host, '[]');
        if ($bare === 'localhost' || $bare === '::1' || str_starts_with($bare, '127.')) {
            $address = Node::query()->whereKey($this->nodeId())->value('wireguard_ip');
            $address = is_string($address) ? $address
                : throw new ResourceOperationException('ai_router.node_invalid', 'The router Node has no WireGuard address to reach its local router URL.', 409);
            $host = str_contains($address, ':') ? '['.$address.']' : $address;
        }

        return $parts['scheme'].'://'.$host.(isset($parts['port']) ? ':'.$parts['port'] : '');
    }

    public function managementKey(): ?string
    {
        return $this->settings->get($this->scope(), AiRouterSettings::ManagementKey);
    }

    public function readToken(): ?string
    {
        return $this->settings->get($this->scope(), AiRouterSettings::ReadToken);
    }

    public function controlToken(): ?string
    {
        return $this->settings->get($this->scope(), AiRouterSettings::ControlToken);
    }

    public function enable(
        int $nodeId,
        string $cacheConnection,
        string $routerUrl,
        string $managementKey,
        string $readToken,
        string $controlToken,
        #[SensitiveParameter] ?string $clientKey = null,
    ): void {
        DB::transaction(function () use ($nodeId, $cacheConnection, $routerUrl, $managementKey, $readToken, $controlToken, $clientKey): void {
            app(ProcessOwnershipClaim::class)->forNode($nodeId, AiRouterProcess::NAME);
            $scope = $this->scope();
            $this->settings->put($scope, AiRouterSettings::Enabled, '1');
            $this->settings->put($scope, AiRouterSettings::NodeId, (string) $nodeId);
            $this->settings->put($scope, AiRouterSettings::CacheConnection, $cacheConnection);
            $this->settings->put($scope, AiRouterSettings::RouterUrl, $routerUrl);
            $this->settings->put($scope, AiRouterSettings::ManagementKey, $managementKey, SettingValueProtection::Secret);
            $this->settings->put($scope, AiRouterSettings::ReadToken, $readToken, SettingValueProtection::Secret);
            $this->settings->put($scope, AiRouterSettings::ControlToken, $controlToken, SettingValueProtection::Secret);
            // A setup without it keeps the one it stored before.
            if ($clientKey !== null) {
                $this->settings->put($scope, AiRouterSettings::ClientKey, $clientKey, SettingValueProtection::Secret);
            }
        });
    }

    /**
     * Every stored setting, for {@see self::restore()} after a setup whose publication did not happen.
     *
     * @return array<string, ?string>
     */
    public function capture(): array
    {
        $scope = $this->scope();

        return array_combine(self::Keys, array_map(fn (string $key): ?string => $this->settings->get($scope, $key), self::Keys));
    }

    /** @param array<string, ?string> $captured What {@see self::capture()} read. */
    public function restore(#[SensitiveParameter] array $captured): void
    {
        DB::transaction(function () use ($captured): void {
            $scope = $this->scope();
            foreach (self::Keys as $key) {
                $value = $captured[$key] ?? null;
                if ($value === null) {
                    $this->settings->delete($scope, $key);
                } else {
                    $this->settings->put($scope, $key, $value, in_array($key, self::Secrets, true) ? SettingValueProtection::Secret : SettingValueProtection::Plain);
                }
            }
        });
    }

    public function disable(): void
    {
        $scope = $this->scope();
        $this->settings->put($scope, AiRouterSettings::Enabled, '0');
        $this->settings->delete($scope, AiRouterSettings::ManagementKey);
        $this->settings->delete($scope, AiRouterSettings::ReadToken);
        $this->settings->delete($scope, AiRouterSettings::ControlToken);
        $this->settings->delete($scope, AiRouterSettings::ClientKey);
    }

    private function scope(): SettingScope
    {
        return new SettingScope(SettingScopeType::Gateway);
    }
}
