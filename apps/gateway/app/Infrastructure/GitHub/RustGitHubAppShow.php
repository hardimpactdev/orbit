<?php

declare(strict_types=1);

namespace App\Infrastructure\GitHub;

use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Processes\CommandDeadline;
use DateTimeInterface;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Request;
use Illuminate\Support\Facades\Http;

/** The private transport accepts only the redacted registered App and its public observation. */
final readonly class RustGitHubAppShow
{
    public function __construct(private CommandDeadline $deadline) {}

    /** @param list<array<string, mixed>> $rows */
    public static function canonical(array $rows): bool
    {
        return array_all($rows, static fn (array $row): bool => array_keys($row) === ['id', 'account', 'type', 'repositories', 'suspended']
            && is_int($row['id']) && $row['id'] > 0 && is_string($row['account'])
            && in_array($row['type'], ['user', 'organization'], true)
            && in_array($row['repositories'], ['all', 'selected'], true) && is_bool($row['suspended']));
    }

    /** @return array{seconds: int, microseconds: int} */
    public static function instant(DateTimeInterface $date): array
    {
        return ['seconds' => $date->getTimestamp(), 'microseconds' => (int) $date->format('u')];
    }

    /**
     * @param  array{name: ?string, slug: ?string, app_id: ?int, owner: ?string, url: ?string, settings_url: ?string}  $app
     * @param  list<array<string, mixed>>  $rows
     * @param  array{literal: string, observed: array{seconds: int, microseconds: int}, cutoff: array{seconds: int, microseconds: int}}|null  $time
     * @return array<string, mixed>
     */
    public function project(Request $request, string $socket, array $app, array $rows, ?array $time): array
    {
        try {
            $reply = Http::withoutRedirecting()->connectTimeout(1)->timeout($this->deadline->cap(15))
                ->withOptions(['proxy' => '', 'curl' => [CURLOPT_UNIX_SOCKET_PATH => $socket]])
                ->withHeaders([
                    'X-Orbit-Ingress-Peer' => $request->server->getString('REMOTE_ADDR'),
                    'X-Orbit-Request-Id' => $request->attributes->getString('orbit.request_id'),
                ])
                ->acceptJson()->post('http://127.0.0.1/api/v1/github/app/show', [
                    'app' => $app, 'installations' => $rows, 'time' => $time,
                ]);
        } catch (ConnectionException) {
            throw self::unavailable();
        }

        $data = $reply->json();
        $status = is_array($data) ? ($data['installations_status'] ?? null) : null;
        if (! $reply->ok() || ! in_array($status, $time === null ? ['unknown'] : ['current', 'stale'], true)
            || $data !== ['status' => 'registered', ...$app, 'installations' => $rows,
                'installations_status' => $status, 'observed_at' => $time['literal'] ?? null]) {
            throw self::unavailable();
        }

        return $data;
    }

    private static function unavailable(): ResourceOperationException
    {
        return new ResourceOperationException('github.app_show_unavailable', 'The Gateway could not project the GitHub App.', 503);
    }
}
