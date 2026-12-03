<?php

declare(strict_types=1);

use App\Domain\Metrics\MetricsContainerPlan;
use App\Infrastructure\Metrics\MetricsConfigurationRenderer;
use App\Infrastructure\Metrics\PrometheusConfigRenderer;
use Illuminate\Foundation\Testing\LazilyRefreshDatabase;
use Illuminate\Support\Facades\File;
use Illuminate\Support\Facades\Process;
use Symfony\Component\Yaml\Yaml;

uses(LazilyRefreshDatabase::class);

it('publishes the rule file and mounts it for either metrics execution plan', function (): void {
    $files = app(MetricsConfigurationRenderer::class)->publicFiles([['name' => 'services', 'address' => '10.44.0.2']]);
    $config = Yaml::parse($files['/etc/orbit/metrics/prometheus.yml']);
    expect($config['rule_files'])->toBe([PrometheusConfigRenderer::PoolRulesPath]);
    $rules = Yaml::parse($files[PrometheusConfigRenderer::HostPoolRulesPath])['groups'][0]['rules'];
    expect(array_column($rules, 'alert'))->toBe(['OrbitZfsPoolFillWarning', 'OrbitZfsPoolFillCritical']);
    foreach ([false, true] as $pinned) {
        $service = app(MetricsContainerPlan::class)->for(1, '10.44.0.2', $files, $pinned)['services'][0];
        expect($service['check']['volumes'])->toContain(PrometheusConfigRenderer::HostPoolRulesPath.':'.PrometheusConfigRenderer::PoolRulesPath.':ro');
    }
});

it('collects every pool and removes stale samples when ZFS is absent or unreadable', function (): void {
    $directory = sys_get_temp_dir().'/orbit-zfs-test-'.bin2hex(random_bytes(8));
    File::makeDirectory($directory);
    $output = $directory.'/pools.prom';
    $zpool = $directory.'/zpool';
    $run = fn (string $device) => Process::env(['PATH' => $directory.':/usr/bin:/bin'])
        ->run(['/bin/sh', resource_path('metrics/zfs-pools.sh'), $output, $device]);
    try {
        File::put($zpool, "#!/bin/sh\nprintf 'orbit-instances\\t1000\\t850\\ntank\\t500\\t100\\n'\n");
        chmod($zpool, 0755);
        expect($run('/dev/null')->successful())->toBeTrue()
            ->and(File::get($output))->toBe(
                "orbit_zfs_pool_size_bytes{pool=\"orbit-instances\"} 1000\n"
                ."orbit_zfs_pool_allocated_bytes{pool=\"orbit-instances\"} 850\n"
                ."orbit_zfs_pool_size_bytes{pool=\"tank\"} 500\n"
                ."orbit_zfs_pool_allocated_bytes{pool=\"tank\"} 100\n",
            );
        expect($run($directory.'/missing-device')->successful())->toBeTrue()->and(is_file($output))->toBeFalse();
        File::put($output, 'stale');
        File::put($zpool, "#!/bin/sh\nprintf 'orbit-instances\\t0\\t850\\n'\n");
        expect($run('/dev/null')->successful())->toBeFalse()->and(is_file($output))->toBeFalse();
    } finally {
        File::deleteDirectory($directory);
    }
});
