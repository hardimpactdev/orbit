<?php

declare(strict_types=1);

namespace App\Domain\Gateway;

use App\Domain\Nodes\RoleName;
use App\Domain\Routes\RoutePublication;
use App\Domain\Shared\LifecycleStatus;
use App\Domain\WireGuard\VpnSettings;
use App\Infrastructure\AppDev\DevelopmentDnsConfigRenderer;
use App\Infrastructure\AppDev\PrivateDnsAnswerCatalog;
use App\Models\Node;
use App\Models\Route;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Str;

/** Admits the Gateway node's origin and private Route origins that target an Instance. */
final readonly class BrowserOriginPolicy
{
    public function __construct(private VpnSettings $vpnSettings) {}

    public function allows(string $origin): bool
    {
        $host = $this->httpsHost($origin);

        if ($host === null) {
            return false;
        }

        return $this->allowsInstanceHost($host) || $host === $this->gatewayHost();
    }

    private function allowsInstanceHost(string $host): bool
    {
        return Route::query()
            ->where('domain', $host)
            ->where('publication', RoutePublication::Private)
            ->has('targets')
            ->exists() && $this->inDevelopmentZone($host);
    }

    private function inDevelopmentZone(string $host): bool
    {
        $zones = Cache::remember('browser-origin.development-zones', 60, static function (): array {
            $records = app(DevelopmentDnsConfigRenderer::class)->tldRecords();

            $suffixes = PrivateDnsAnswerCatalog::fromDnsmasqConfiguration(implode("\n", $records))->suffixes;

            // Operator-chosen zones can overlap public DNS. Only private-use namespaces qualify.
            return array_filter(array_keys($suffixes), static fn (string $zone): bool => Str::endsWith('.'.$zone, ['.test', '.internal', '.home.arpa']));
        });

        return array_any($zones, static fn (string $zone): bool => $host === $zone || str_ends_with($host, '.'.$zone));
    }

    /** The lowercase host of an `https://host[:443]` origin, or null for anything else. */
    private function httpsHost(string $origin): ?string
    {
        if (preg_match('#^https://([a-z0-9](?:[a-z0-9.-]*[a-z0-9])?)(?::443)?\z#', strtolower($origin), $matches) !== 1) {
            return null;
        }

        return $matches[1];
    }

    private function gatewayHost(): ?string
    {
        $name = Node::query()
            ->where('status', LifecycleStatus::Active)
            ->whereHas('roles', static fn ($query) => $query
                ->where('role', RoleName::Gateway)
                ->where('status', LifecycleStatus::Active))
            ->value('name');

        return is_string($name) ? strtolower("{$name}.{$this->vpnSettings->domain()}") : null;
    }
}
