<?php

declare(strict_types=1);

namespace App\Infrastructure\Metrics;

/**
 * Every trace Metrics leaves on a node, and the proof Orbit owns each one.
 */
final readonly class MetricsFootprint
{
    public const string ExporterPackage = 'prometheus-node-exporter';

    public const string ExporterService = 'prometheus-node-exporter';

    public const string ExporterDropInDirectory = '/etc/systemd/system/prometheus-node-exporter.service.d';

    public const string ExporterDropIn = '/etc/systemd/system/prometheus-node-exporter.service.d/orbit.conf';

    /** The first line of the drop-in, and the only proof that Orbit wrote it. */
    public const string ExporterDropInMarker = '# Managed by Orbit: metrics';

    /** The port the exporter listens on, and the port its UFW rule opens. */
    public const string ExporterPort = '9100';

    /** The folder whose `.prom` files the exporter's textfile collector reads. The `ci-runner` role writes its runner state there. */
    public const string ExporterTextfileDirectory = '/var/lib/prometheus/node-exporter';

    public const string FpmUnit = 'orbit-fpm-exporter.service';

    public const string ZfsTimer = 'orbit-zfs-pools.timer';

    public const string ZfsService = 'orbit-zfs-pools.service';

    public const string ZfsScript = '/etc/orbit/service-metrics/zfs-pools.sh';

    public const string ZfsSamples = self::ExporterTextfileDirectory.'/orbit_zfs_pools.prom';

    public const array ZfsFiles = [
        '/etc/systemd/system/'.self::ZfsTimer,
        '/etc/systemd/system/'.self::ZfsService,
        self::ZfsScript,
        self::ZfsSamples,
    ];

    public const array ExporterUnits = [
        self::ExporterService.'.service', self::CadvisorService.'.service', self::FpmUnit,
        self::ZfsTimer, self::ZfsService,
    ];

    /** The port Grafana listens on, and the port the Gateway upstream rule opens. */
    public const string PublicationPort = '3000';

    public const string GrafanaPasswordPath = '/etc/orbit/metrics/grafana/admin-password';

    public const array GrafanaPasswordOwner = ['uid' => 472, 'gid' => 472, 'mode' => '0400'];

    public const string ExporterFirewallComment = 'orbit:metrics-node-exporter';

    public const string PublicationFirewallComment = 'orbit:metrics-grafana-upstream';

    public const string PublicationFirewallDenyComment = 'orbit:metrics-grafana-isolation';

    public const string WireGuardInterface = 'orbit';

    public const string CadvisorBinaryPath = '/usr/local/bin/orbit-cadvisor';

    public const string CadvisorSha256 = '6f258bed28113218c88729634c47ead8d928b81b1504b75fd911b98d29003a87';

    public const string CadvisorUnitPath = '/etc/systemd/system/orbit-cadvisor.service';

    public const string CadvisorService = 'orbit-cadvisor';

    /** The first line of the unit, and the only proof that Orbit owns it. */
    public const string CadvisorUnitMarker = '# Managed by Orbit: metrics-cadvisor';

    /** The port cAdvisor listens on, and the port its UFW rule opens. */
    public const string CadvisorPort = '9102';

    public const string CadvisorFirewallComment = 'orbit:metrics-cadvisor';
}
