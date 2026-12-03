<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

use App\Domain\Instances\InstanceContainer;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Schedule;

final class ContainerScheduleUnits
{
    /** @return array{service: string, timer: string, trigger: string, script: string, service_bytes: string, timer_bytes: string, trigger_bytes: string} */
    public static function render(Schedule $schedule, Instance $instance): array
    {
        $id = $schedule->id;
        $calendar = $schedule->calendar;
        $timeout = $schedule->timeout_seconds;
        if (preg_match('/\A[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\z/D', $id) !== 1
            || preg_match('/\A[\x20-\x7e]{1,255}\z/D', $calendar) !== 1
            || $timeout < 1 || $timeout > 86400) {
            throw new ResourceOperationException('schedule.calendar_invalid', 'The container Schedule has an invalid identity, calendar or timeout.', 422);
        }

        $prefix = 'orbit-schedule-'.$id;
        $service = $prefix.'.service';
        $script = '/etc/orbit/schedules/'.$id.'.sh';
        $directory = self::directive(InstanceContainer::application($instance));
        $environment = self::directive(InstanceContainer::environmentFile($instance));
        $path = self::directive(InstanceContainer::path($instance->project));
        $calendar = str_replace('%', '%%', $calendar);

        return [
            'service' => $service,
            'timer' => $prefix.'.timer',
            'trigger' => $prefix.'-manual.timer',
            'script' => $script,
            'service_bytes' => <<<UNIT
                [Unit]
                Description=Orbit Schedule {$id}
                X-Orbit-Schedule-ID={$id}
                After=network.target

                [Service]
                Type=oneshot
                User=www-data
                Group=www-data
                UMask=0007
                WorkingDirectory={$directory}
                Environment=HOME=/var/www
                Environment=PATH={$path}
                EnvironmentFile=-{$environment}
                ExecStart=/bin/bash {$script}
                TimeoutStartSec={$timeout}
                TimeoutStopSec=5
                SyslogIdentifier={$prefix}

                UNIT,
            'timer_bytes' => <<<UNIT
                [Unit]
                Description=Orbit Schedule timer {$id}
                X-Orbit-Schedule-ID={$id}

                [Timer]
                OnCalendar={$calendar}
                Persistent=false
                DeferReactivation=true
                AccuracySec=1s
                Unit={$service}

                [Install]
                WantedBy=timers.target

                UNIT,
            'trigger_bytes' => <<<UNIT
                [Unit]
                Description=Orbit manual trigger for Schedule {$id}

                [Timer]
                OnActiveSec=1s
                Persistent=false
                RemainAfterElapse=true
                AccuracySec=1us
                Unit={$service}

                [Install]
                WantedBy=timers.target

                UNIT,
        ];
    }

    private static function directive(string $value): string
    {
        if (preg_match('/[\x00-\x1f\x7f]/', $value) === 1) {
            throw new ResourceOperationException('schedule.target_unavailable', 'The container Schedule path is invalid.', 409);
        }

        return strtr($value, ['\\' => '\x5c', ' ' => '\x20', '"' => '\x22', "'" => '\x27', '$' => '\x24', '%' => '%%']);
    }
}
