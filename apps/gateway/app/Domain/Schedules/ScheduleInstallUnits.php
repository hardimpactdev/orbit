<?php

declare(strict_types=1);

namespace App\Domain\Schedules;

/** Renders the public unit files for a retained, disabled Schedule. */
final class ScheduleInstallUnits
{
    /** @param array<string,mixed> $input
     * @return array{service:string,timer:string}|null
     */
    public static function render(array $input): ?array
    {
        $context = [];
        foreach (['user', 'group', 'home', 'working_directory', 'shell'] as $key) {
            $value = $input[$key] ?? null;
            if (! is_string($value) || preg_match(in_array($key, ['user', 'group'], true)
                ? '/\A[a-z_][a-z0-9_-]{0,255}\z/D'
                : '~\A/[^\p{Cc}]{0,4095}\z~Du', $value) !== 1) {
                return null;
            }
            $context[$key] = $value;
        }
        $id = $input['id'] ?? null;
        $digest = $input['command_hash'] ?? null;
        $timeout = $input['timeout_seconds'] ?? null;
        $calendar = $input['calendar'] ?? null;
        if (! is_string($id) || preg_match('/\A[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\z/D', $id) !== 1
            || ! is_string($digest) || preg_match('/\A[0-9a-f]{64}\z/D', $digest) !== 1
            || ! is_int($timeout) || $timeout < 1 || $timeout > 86400
            || ! is_string($calendar) || preg_match('/\A[\x20-\x7e]{1,255}\z/D', $calendar) !== 1
            || ! is_bool($login = $input['login_shell'] ?? null)) {
            return null;
        }
        $context['login_shell'] = $login;
        $encoded = json_encode($context, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE | JSON_UNESCAPED_LINE_TERMINATORS);
        $replace = [
            '{{id}}' => $id,
            '{{command_hash}}' => $digest,
            '{{context}}' => $encoded,
            '{{timeout_seconds}}' => (string) $timeout,
            '{{user}}' => $context['user'],
            '{{group}}' => $context['group'],
            '{{working_directory}}' => str_replace('%', '%%', $context['working_directory']),
            '{{calendar}}' => str_replace('%', '%%', $calendar),
        ];

        return [
            'service' => strtr(<<<'UNIT'
[Unit]
Description=Orbit Schedule {{id}}
X-Orbit-Schedule-ID={{id}}
X-Orbit-Command-SHA256={{command_hash}}
X-Orbit-Execution-Context={{context}}
X-Orbit-Timeout-Seconds={{timeout_seconds}}
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
User={{user}}
Group={{group}}
WorkingDirectory={{working_directory}}
ExecStart=/usr/bin/curl --disable --silent --fail --max-time 10 --proto =https --noproxy "*" --cacert /etc/orbit/agent/ca.pem --request POST --header "Idempotency-Key: ${INVOCATION_ID}" --output /dev/null https://gateway.orbit/api/v1/schedules/{{id}}/run
TimeoutStartSec=15

UNIT, $replace),
            'timer' => strtr(<<<'UNIT'
[Unit]
Description=Orbit Schedule timer {{id}}
X-Orbit-Schedule-ID={{id}}

[Timer]
OnCalendar={{calendar}}
Persistent=true
Unit=orbit-schedule-{{id}}.service

[Install]
WantedBy=timers.target

UNIT, $replace),
        ];
    }
}
