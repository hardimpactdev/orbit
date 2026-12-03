<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Infrastructure\Metrics\MetricsFootprint;

/** Fixed Orbit-owned paths. Packages, accounts, releases and application data are retained. */
final readonly class NodeRemovalResources
{
    /** @param array<string,mixed> $ssh
     * @return array{units:list<string>,files:list<array<string,mixed>>,directories:list<array<string,mixed>>}
     */
    public static function footprints(array $ssh, bool $observer = false): array
    {
        $units = MetricsFootprint::ExporterUnits;
        $files = [MetricsFootprint::ExporterDropIn,
            MetricsFootprint::CadvisorUnitPath, '/etc/systemd/system/'.MetricsFootprint::FpmUnit,
            MetricsFootprint::CadvisorBinaryPath, '/usr/local/bin/orbit-fpm-exporter', ...MetricsFootprint::ZfsFiles];
        $directories = ['/etc/orbit/service-metrics'];
        if ($observer) {
            array_unshift($units, 'orbit-agent.service');
            $files = [...$files, '/etc/systemd/system/orbit-agent.service', '/usr/local/bin/orbit-agent'];
            $directories[] = '/etc/orbit/agent';
        }
        $rows = static fn (array $paths): array => array_values(array_map(static fn (string $path): array => ['ssh' => $ssh, 'path' => $path], $paths));

        return ['units' => $units, 'files' => $rows($files), 'directories' => $rows($directories)];
    }
}
