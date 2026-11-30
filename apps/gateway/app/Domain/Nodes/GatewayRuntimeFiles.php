<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Domain\GatewayReleases\GatewayReleaseHost;
use App\Domain\GatewayReleases\GatewayReleaseLayout;
use App\Infrastructure\Engine\GatewayBus;
use App\Infrastructure\Gateway\GatewayHorizon;
use App\Infrastructure\Gateway\GatewayQueueRedis;
use App\Infrastructure\Processes\SystemdProcessRenderer;
use App\Models\Node;
use App\Models\Process;
use Illuminate\Support\Facades\Config;

/**
 * The Gateway Node's own static runtime: its PHP-FPM pool, host retention, the agent-view subscriber, the runtime
 * hibernator, and the scheduler and Horizon units where no Process runs them. A release changes none of them, so the gateway role's convergence owns them. It also removes what the
 * retired release unit left: its timer and services, and the Documents PHP-FPM start hook.
 */
final readonly class GatewayRuntimeFiles
{
    public const string Pool = '/etc/php/8.5/fpm/pool.d/orbit-gateway.conf';

    /**
     * Settings of the Gateway environment that no code reads any more. The gateway role's convergence removes them from the shared env
     * file; a key leaves this list once no Gateway has it (docs/reference/old-paths.md).
     */
    public const array RetiredSettings = ['ORBIT_TASK_VMS_UPCLOUD_TOKEN_FILE', 'ORBIT_TASK_VMS_UPCLOUD_MAX_VMS', 'ORBIT_TASK_VMS_UPCLOUD_PLAN',
        'ORBIT_TASK_VMS_UPCLOUD_DISK_GB', 'ORBIT_SWAMP_DIRECT_WRITERS', 'ORBIT_TASK_VMS_ENABLED', 'ORBIT_TASK_VMS_CONTAINER_PLACEMENT',
        'ORBIT_TASK_VMS_DEV_CLUSTER_ID', 'ORBIT_TASK_VMS_WIREGUARD_RANGE', 'ORBIT_TASK_VMS_SWAMP_HOST', 'ORBIT_TASK_VMS_MEDIUM_PROJECTS',
        'ORBIT_TASK_VMS_LARGE_PROJECTS', 'ORBIT_TASK_VMS_PI_ARTIFACT_PATH', 'ORBIT_TASK_VMS_PI_ARTIFACT_SHA256', 'ORBIT_TASK_VMS_PI_MODELS',
        'ORBIT_TASK_VMS_INCUS_HOSTS', 'ORBIT_TASK_VMS_TOPOLOGY_PATHS', 'ORBIT_PI_PORT', 'ORBIT_SWAMP_PROOF_CLUB_API_KEY'];

    /**
     * The tmpfiles rule that creates `/run/orbit` at every boot, owned by `orbit`. The Documents cleanup state lives under it and never
     * creates a missing parent, and the scheduler and Horizon may run as Processes or as the units below, so the folder has this one owner.
     */
    public const string RuntimeTmpfiles = '/etc/tmpfiles.d/orbit-gateway.conf';

    public const string RuntimeTmpfilesRule = "# Managed by Orbit. The Gateway's runtime folder, for the Documents cleanup state.\nd /run/orbit 0755 orbit orbit -\n";

    /** The release unit's files; its timer is stopped before they go. */
    public const array ReleaseUnits = ['orbit-gateway-release.timer', 'orbit-gateway-release.service', 'orbit-gateway-release-run@.service'];

    /**
     * Host units a container Gateway no longer runs: the fleet converge timer ran from the host checkout, and the engine
     * consumer once a release handover moved it into the live container. The gateway role stops and disables them before
     * their files go.
     */
    public const array RetiredHostUnits = ['orbit-gateway-engine.service', 'orbit-fleet-converge.service', 'orbit-fleet-converge.timer'];

    /**
     * The Gateway's scheduler: a timer that starts one `schedule:run` each minute on the minute. A run stays to the end of its
     * minute for the sub-minute entries; a tick that finds it still active starts no second run. `orbit-gateway-schedule.service`
     * was the long-running `schedule:work` unit this replaced; the role removes it.
     */
    public const array SchedulerUnits = ['orbit-gateway-scheduler.timer', 'orbit-gateway-scheduler.service'];

    public const string RetiredSchedulerUnit = 'orbit-gateway-schedule.service';

    /**
     * The scheduler is always the timer and oneshot service here. Horizon runs as the Gateway Node's Process `horizon` where an
     * operator made it; a Gateway without it gets the unit here, so its role is all it needs to record finished runs. Horizon runs
     * only when a queue is configured. Both find `/run/orbit` through the tmpfiles rule {@see self::RuntimeTmpfiles}.
     *
     * @return array{directories: list<array<string, string>>, files: list<array<string, string>>, units: list<array{name: string, unit: string, start?: false}>}
     */
    public function render(?Node $node = null): array
    {
        $application = Config::string('orbit.gateway_checkout');
        $home = Config::string('orbit.home');
        $file = static fn (string $path, string $content, string $ensure = 'present'): array => ['path' => $path, 'ensure' => $ensure,
            'content' => $content, 'owner' => 'root', 'group' => 'root', 'mode' => '0644'];
        $inventory = $node === null ? null : GatewayReleaseHost::inventory($node);
        $storage = $inventory === null ? $application.'/storage' : GatewayReleaseLayout::fromConfig()->storagePath();
        $log = str_replace(['\\', '"'], ['\\\\', '\\"'], $storage.'/logs/laravel.log');

        $directory = static fn (string $path): array => ['path' => $path, 'owner' => 'root', 'group' => 'root', 'mode' => '0755'];
        // The machine bus (ADR 0271): only a Gateway with the engine's keys runs nats-server and the state machine.
        $bus = GatewayBus::config();

        $files = [
            $file(self::RuntimeTmpfiles, self::RuntimeTmpfilesRule),
        ];
        if ($inventory === null) {
            array_unshift($files, $file(self::Pool, $this->pool($application, $home)));
            $files[] = $file('/etc/systemd/system/'.self::RetiredSchedulerUnit, '', 'absent');
            $files[] = $file('/etc/systemd/system/orbit-runtime-hibernator.service', $this->service('Orbit runtime hibernator', 'oneshot', 'orbit:runtime-hibernator'));
        } elseif ($inventory->hostRetired) {
            // The second serving container replaces the first move's host rollback.
            $files[] = $file(self::Pool, '', 'absent');
            foreach (Process::query()->where('owner_type', Node::class)->where('owner_id', $node->id)
                ->where('runtime', 'systemd')->whereIn('name', GatewayReleaseHost::Processes)->get() as $process) {
                $files[] = $file('/etc/systemd/system/'.app(SystemdProcessRenderer::class)->unitName($process), '', 'absent');
            }
            foreach (['orbit-runtime-hibernator.service', 'orbit-runtime-hibernator.timer', 'orbit-agent-view.service', self::RetiredSchedulerUnit, ...self::SchedulerUnits, 'orbit-gateway-horizon.service', ...self::RetiredHostUnits] as $unit) {
                // Until a handover moved the engine, the host consumer is the Gateway's only one.
                if ($unit === 'orbit-gateway-engine.service' && ! $inventory->engineInContainer) {
                    continue;
                }
                $files[] = $file('/etc/systemd/system/'.$unit, '', 'absent');
            }
        }

        return [
            'directories' => [$directory('/etc/systemd/journald.conf.d'), $directory('/etc/systemd/system/logrotate.timer.d'),
                ...($bus === null ? [] : [$directory(dirname(GatewayBus::ConfigPath))])],
            'files' => [
                ...$files,
                $file('/etc/systemd/journald.conf.d/orbit-retention.conf', "# Managed by Orbit.\n[Journal]\nSystemMaxUse=".Config::integer('retention.journal_max_mb')
                    ."M\nSystemKeepFree=".Config::integer('retention.journal_keep_free_mb')."M\nRuntimeMaxUse=".Config::integer('retention.journal_runtime_max_mb')
                    ."M\nMaxRetentionSec=".Config::integer('retention.journal_days')."day\n"),
                $file('/etc/logrotate.d/orbit-gateway', "# Managed by Orbit. Daily Laravel logs rotate through Laravel itself.\n\"{$log}\" {\n    su orbit orbit\n    daily\n"
                    .'    maxsize '.Config::integer('retention.log_rotate_mb')."M\n    rotate ".Config::integer('retention.log_rotate_keep')
                    ."\n    missingok\n    notifempty\n    compress\n    copytruncate\n}\n"),
                $file('/etc/systemd/system/logrotate.timer.d/orbit-retention.conf', "# Managed by Orbit.\n[Timer]\nOnCalendar=\nOnCalendar=hourly\nAccuracySec=1m\nRandomizedDelaySec=0\nPersistent=false\n"),
                ...array_map(static fn (string $unit): array => $file('/etc/systemd/system/'.$unit, '', 'absent'), self::ReleaseUnits),
                $file('/etc/systemd/system/php8.5-fpm.service.d/orbit-document-cleanup.conf', '', 'absent'),
                $file('/etc/orbit/php-fpm-start-hooks', '', 'absent'),
                ...($bus === null ? [] : [$file(GatewayBus::ConfigPath, $bus)]),
            ],
            // The bus server stays on the host in both modes; the release containers reach it over the bridge.
            'units' => $inventory !== null ? ($bus === null ? [] : [['name' => 'nats-server.service', 'unit' => GatewayBus::serverUnit($bus)]]) : [
                ['name' => 'orbit-agent-view.service', 'unit' => $this->service('Orbit agent view subscriber', 'simple', 'orbit:agent-view',
                    "Restart=always\nRestartSec=2\nMemoryMax=256M\n\n[Install]\nWantedBy=multi-user.target\n")],
                ...$this->recorder($node),
                ...($bus === null ? [] : [
                    ['name' => 'nats-server.service', 'unit' => GatewayBus::serverUnit($bus)],
                    ['name' => 'orbit-gateway-engine.service', 'unit' => $this->service('Orbit Gateway state machine', 'simple', 'orbit:engine-consume',
                        "Restart=always\nRestartSec=2\nMemoryMax=256M\n\n[Install]\nWantedBy=multi-user.target\n", 'nats-server.service')],
                ]),
                ['name' => 'orbit-runtime-hibernator.timer', 'unit' => "[Unit]\nDescription=Orbit runtime hibernator timer\n\n[Timer]\nOnBootSec=2min\n"
                    .'OnUnitActiveSec='.Config::integer('orbit.hibernation.sweep_seconds')."s\nPersistent=true\nUnit=orbit-runtime-hibernator.service\n\n[Install]\nWantedBy=timers.target\n"],
            ],
        ];
    }

    /**
     * The scheduler and, where no Process of the Node runs it, Horizon, which record finished runs. The bootstrap of a new
     * Gateway starts the same units before its first run (docs/reference/node-provisioning.md, "The Swamp control plane"), so that run is recorded before
     * the role converges; the role then finds them unchanged.
     *
     * @return list<array{name: string, unit: string, start?: false}>
     */
    public function recorder(?Node $node = null): array
    {
        $owned = $node instanceof Node
            ? Process::query()->where('owner_type', Node::class)->where('owner_id', $node->id)->pluck('name')->all()
            : [];
        $scheduler = [
            ['name' => 'orbit-gateway-scheduler.timer', 'unit' => "[Unit]\nDescription=Orbit Gateway scheduler\n\n[Timer]\nOnCalendar=*-*-* *:*:00\n"
                ."AccuracySec=1s\nRandomizedDelaySec=0\nPersistent=false\nUnit=orbit-gateway-scheduler.service\n\n[Install]\nWantedBy=timers.target\n"],
            // The timer alone starts it: the role writes it and never starts or enables it.
            ['name' => 'orbit-gateway-scheduler.service', 'unit' => $this->service('Orbit Gateway scheduler run', 'oneshot', 'schedule:run', '', '', $this->keptForRollback()), 'start' => false],
        ];
        $longRunning = fn (string $name, string $description, string $artisan, string $stop = '', string $after = ''): array => ['name' => "orbit-gateway-{$name}.service",
            'unit' => $this->service($description, 'simple', $artisan, "Restart=always\nRestartSec=2\n{$stop}\n[Install]\nWantedBy=multi-user.target\n", $after)];

        return [
            ...$scheduler,
            ...in_array('horizon', $owned, true) || ! GatewayQueueRedis::configured() ? [] : [$longRunning('horizon', 'Orbit Gateway queue', 'horizon', implode("\n", [...GatewayHorizon::stopDirectives(), '']), 'valkey-server.service')],
        ];
    }

    /**
     * `$after` orders the unit after more units: Horizon drains through its queue, so it stops before a Valkey on the same machine (no-op without one).
     */
    private function service(string $description, string $type, string $artisan, string $extra = '', string $after = '', string $condition = ''): string
    {
        $application = Config::string('orbit.gateway_checkout');

        return "[Unit]\nDescription={$description}\nAfter=".implode(' ', array_filter(['network-online.target', $after]))."\nWants=network-online.target\n\n[Service]\nType={$type}\n{$condition}User=orbit\n"
            ."WorkingDirectory={$this->directive($application)}\nEnvironment=ORBIT_HOME={$this->directive(Config::string('orbit.home'))}\n"
            ."ExecStart=\"/usr/bin/php8.5\" {$this->argument($application.'/artisan')} \"{$artisan}\"\n{$extra}";
    }

    /**
     * The scheduler run's condition: the release kept for rollback runs nothing, also when a controller from before the timer
     * left its timer enabled. A Gateway on its host has no container inventory and always runs. The same line as in
     * `swamp/ansible/files/gateway-web/orbit-gateway-scheduler.service`.
     */
    private function keptForRollback(): string
    {
        $inventory = Config::string('orbit.home').'/gateway-containers.json';
        $revision = dirname(Config::string('orbit.gateway_checkout'), 2).'/REVISION';

        return "# The release kept for rollback runs nothing, also when a controller from before this unit left its timer enabled.\n"
            ."ExecCondition=/bin/sh -c 'test ! -e {$inventory} || test \"$$(jq -r \".old // empty\" {$inventory})\" != \"$$(cat {$revision} 2>/dev/null)\"'\n";
    }

    /** A systemd directive value, escaped as the agent wrote it: `%` doubles, and blanks, quotes, `$` and `\` become `\xNN`. */
    private function directive(string $value): string
    {
        return (string) preg_replace_callback('/[\x00-\x20"\'$\\\\\x7f]|%/', static fn (array $match): string => $match[0] === '%' ? '%%'
            : sprintf('\\x%02x', ord($match[0])), $value);
    }

    /** A quoted systemd command argument, escaped as the agent wrote it. */
    private function argument(string $value): string
    {
        return '"'.str_replace(['\\', '"', '$', '%'], ['\\\\', '\\"', '$$', '%%'], $value).'"';
    }

    private function pool(string $application, string $home): string
    {
        return <<<FPM
            [orbit-gateway]
            user = orbit
            group = orbit
            listen = /run/php/orbit-gateway.sock
            listen.owner = orbit
            listen.group = caddy
            listen.mode = 0660
            pm = ondemand
            pm.max_children = 8
            pm.process_idle_timeout = 10s
            pm.max_requests = 100
            request_terminate_timeout = 600s
            chdir = {$application}
            catch_workers_output = yes
            clear_env = yes
            security.limit_extensions = .php
            env[HOME] = /home/orbit
            env[ORBIT_HOME] = {$home}
            env[PATH] = /usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
            php_admin_value[opcache.validate_timestamps] = 1
            php_admin_value[opcache.revalidate_freq] = 0
            php_admin_value[max_execution_time] = 600
            FPM.PHP_EOL;
    }
}
