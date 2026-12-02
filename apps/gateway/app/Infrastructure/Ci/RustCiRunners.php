<?php

declare(strict_types=1);

namespace App\Infrastructure\Ci;

use App\Data\Ci\CiCurrentJobData;
use App\Data\Ci\CiRunnerData;
use App\Data\Ci\CiRunnersData;
use App\Data\Ci\CiRunnerStatsData;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\CommandDeadline;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;
use stdClass;

final readonly class RustCiRunners
{
    public function __construct(private CommandDeadline $deadline) {}

    public function socket(?Request $request): ?string
    {
        $socket = config()->string('orbit.rust_ci_runners_socket');

        return $socket !== '' && $request?->isMethod('GET') && $request->header('X-Orbit-Client') !== 'mcp' ? $socket : null;
    }

    /** @param array<int, list<array{name: string, state: string, service: string, version: ?string, busy: bool}>> $observations */
    public function project(Request $request, string $socket, CiRunnersData $report, array $observations): void
    {
        $payload = $report->toArray();
        foreach ($report->nodes as $index => $node) {
            $payload['nodes'][$index]['runners'] = $observations[$node->node_id];
        }

        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders([
                    'X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
                    'X-Orbit-Request-Id' => $request->attributes->getString('orbit.request_id'),
                ])
                ->acceptJson()->post('http://127.0.0.1/api/v1/private/ci/runners', $payload);
        } catch (ConnectionException) {
            throw self::failed();
        }

        $answer = $reply->object();
        if (! $reply->ok() || ! $answer instanceof stdClass || ($answer->kind ?? null) !== 'report'
            || ! is_array($answer->nodes ?? null) || count($answer->nodes) !== count($report->nodes)) {
            throw self::failed();
        }

        foreach ($report->nodes as $index => $node) {
            $projection = $answer->nodes[$index];
            $records = $observations[$node->node_id];
            if (! $projection instanceof stdClass || ($projection->node_id ?? null) !== $node->node_id
                || ! is_array($projection->runners ?? null) || count($projection->runners) !== count($records)) {
                throw self::failed();
            }
            foreach ($records as $offset => $record) {
                $runner = $projection->runners[$offset];
                if (! $runner instanceof stdClass || ($runner->name ?? null) !== $record['name']
                    || ! property_exists($runner, 'current_job')) {
                    throw self::failed();
                }
                $node->runners[] = new CiRunnerData(
                    name: $record['name'], state: $record['state'], service: $record['service'],
                    busy: $record['busy'], version: $record['version'],
                    current_job: self::current($runner->current_job), stats: self::stats($runner->stats ?? null),
                );
            }
        }
    }

    private static function current(mixed $current): ?CiCurrentJobData
    {
        if ($current === null) {
            return null;
        }
        if (! $current instanceof stdClass || ! is_int($current->job_id ?? null)
            || ! is_string($current->repository ?? null) || ! is_string($current->workflow ?? null) || ! is_string($current->job ?? null)
            || ! property_exists($current, 'started_at') || ($current->started_at !== null && ! is_string($current->started_at))
            || ! property_exists($current, 'url') || ($current->url !== null && ! is_string($current->url))) {
            throw self::failed();
        }

        return new CiCurrentJobData($current->job_id, $current->repository, $current->workflow, $current->job, $current->started_at, $current->url);
    }

    private static function stats(mixed $stats): CiRunnerStatsData
    {
        if (! $stats instanceof stdClass || ! is_int($stats->jobs ?? null) || ! is_int($stats->failed ?? null)
            || $stats->jobs < 0 || $stats->failed < 0 || $stats->failed > $stats->jobs || ! is_int($stats->busy_seconds ?? null)
            || ! property_exists($stats, 'queue_wait_seconds_median') || ($stats->queue_wait_seconds_median !== null && ! is_int($stats->queue_wait_seconds_median))
            || ! property_exists($stats, 'run_seconds_median') || ($stats->run_seconds_median !== null && ! is_int($stats->run_seconds_median))) {
            throw self::failed();
        }

        return new CiRunnerStatsData($stats->jobs, $stats->failed, $stats->queue_wait_seconds_median, $stats->run_seconds_median, $stats->busy_seconds);
    }

    private static function failed(): ResourceOperationException
    {
        return new ResourceOperationException('ci_runner.gateway_read_failed', 'The Gateway could not complete the CI runner view.', 503);
    }
}
