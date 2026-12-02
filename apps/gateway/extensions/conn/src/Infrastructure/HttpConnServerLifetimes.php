<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Infrastructure;

use Carbon\CarbonImmutable;
use Illuminate\Http\Client\ConnectionException;
use Illuminate\Http\Client\PendingRequest;
use Illuminate\Http\Client\Response;
use Illuminate\Support\Facades\Http;
use JsonException;
use Orbit\Extensions\Conn\Domain\ConnServerLifetimes;
use Orbit\Extensions\Conn\Domain\ConnSessionLifetime;
use Orbit\Extensions\Conn\Domain\T3ServerException;
use SensitiveParameter;
use stdClass;
use Throwable;

/** Speaks the Conn Server's session lifetime and client session routes (conn-server `http.rs`, from 0.5.0). */
final readonly class HttpConnServerLifetimes implements ConnServerLifetimes
{
    private const int CONNECT_TIMEOUT_SECONDS = 3;

    private const int TIMEOUT_SECONDS = 10;

    public function untilRevoked(string $baseUrl): bool
    {
        $version = $this->connServerVersion($baseUrl);

        return $version !== null && ConnSessionLifetime::atLeast($version, ConnSessionLifetime::MinimumVersion);
    }

    public function connServerVersion(string $baseUrl): ?string
    {
        // Any failure of the gate, as a TypeScript server or an unreachable one gives, counts as no Conn Server.
        try {
            $response = $this->request()->get($this->endpoint($baseUrl, '/health'));
        } catch (Throwable) {
            return null;
        }
        $server = $response->successful() ? $response->json('server') : null;
        $version = $response->successful() ? $response->json('version') : null;

        // The release with its prerelease, which orders before the release itself; build metadata (`+…`) does not order and goes.
        return $server === 'conn-server' && is_string($version) && preg_match('/\A\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?/', $version, $match) === 1 ? $match[0] : null;
    }

    public function extend(string $baseUrl, #[SensitiveParameter] string $bearer, ?string $sessionId = null): CarbonImmutable
    {
        $body = $this->json($baseUrl, 'extend', fn (): Response => $this->request($bearer)->post($this->endpoint($baseUrl, '/api/auth/clients/extend'),
            [...$sessionId === null ? [] : ['sessionId' => $sessionId], 'sessionTtl' => ConnSessionLifetime::UntilRevoked]));
        $expiresAt = $body['expiresAt'] ?? null;
        if (! is_string($expiresAt) || ($sessionId !== null && ($body['sessionId'] ?? null) !== $sessionId)) {
            throw T3ServerException::malformed($baseUrl, 'extend');
        }

        return $this->timestamp($baseUrl, 'extend', $expiresAt);
    }

    public function revokeSelf(string $baseUrl, #[SensitiveParameter] string $bearer): void
    {
        // No body: the bearer names the session. A 401 after an earlier success is refused as `conn.session_rejected`.
        $this->json($baseUrl, 'logout', fn (): Response => $this->request($bearer)->send('POST', $this->endpoint($baseUrl, ConnSessionLifetime::SelfRevokeRoute)), empty: true);
    }

    /**
     * The reply must be a JSON array of objects, as Conn Server 0.5.0 and later answer it: each with a non-empty string `sessionId`,
     * a string `subject`, a boolean `current` and a `client` object whose `label`, when present, is a string or null. Anything else,
     * as `{}`, or one row that omits a field or has the wrong type, is refused whole: a partial read would let the caller think a held
     * session gone that the server still has.
     */
    public function clients(string $baseUrl, #[SensitiveParameter] string $bearer): array
    {
        $response = $this->send($baseUrl, 'clients', fn (): Response => $this->request($bearer)->get($this->endpoint($baseUrl, '/api/auth/clients')));
        try {
            $rows = json_decode($response->body(), false, 64, JSON_THROW_ON_ERROR);
        } catch (JsonException) {
            throw T3ServerException::malformed($baseUrl, 'clients');
        }
        if (! is_array($rows)) {
            throw T3ServerException::malformed($baseUrl, 'clients');
        }

        return array_map(static function (mixed $row) use ($baseUrl): array {
            if (! $row instanceof stdClass) {
                throw T3ServerException::malformed($baseUrl, 'clients');
            }
            $fields = get_object_vars($row);
            $client = $fields['client'] ?? null;
            $label = $client instanceof stdClass ? (get_object_vars($client)['label'] ?? null) : null;
            $sessionId = $fields['sessionId'] ?? null;
            $subject = $fields['subject'] ?? null;
            $current = $fields['current'] ?? null;
            if (! is_string($sessionId) || $sessionId === '' || ! is_string($subject) || ! is_bool($current)
                || ! $client instanceof stdClass || ($label !== null && ! is_string($label))) {
                throw T3ServerException::malformed($baseUrl, 'clients');
            }

            return ['session_id' => $sessionId, 'subject' => $subject, 'label' => $label, 'current' => $current];
        }, array_values($rows));
    }

    public function revokeClient(string $baseUrl, #[SensitiveParameter] string $bearer, string $sessionId): bool
    {
        $body = $this->json($baseUrl, 'revoke', fn (): Response => $this->request($bearer)->post($this->endpoint($baseUrl, '/api/auth/clients/revoke'), ['sessionId' => $sessionId]));
        if (! is_bool($body['revoked'] ?? null)) {
            throw T3ServerException::malformed($baseUrl, 'revoke');
        }

        return $body['revoked'];
    }

    private function request(#[SensitiveParameter] ?string $bearer = null): PendingRequest
    {
        $request = Http::acceptJson()->connectTimeout(self::CONNECT_TIMEOUT_SECONDS)->timeout(self::TIMEOUT_SECONDS);

        return $bearer === null ? $request : $request->withToken($bearer);
    }

    private function endpoint(string $baseUrl, string $path): string
    {
        return rtrim($baseUrl, '/').$path;
    }

    /**
     * @param  \Closure(): Response  $send
     * @return array<array-key, mixed>
     */
    private function json(string $baseUrl, string $operation, \Closure $send, bool $empty = false): array
    {
        $body = $this->send($baseUrl, $operation, $send)->json();
        if (! is_array($body)) {
            if ($empty) {
                return [];
            }

            throw T3ServerException::malformed($baseUrl, $operation);
        }

        return $body;
    }

    /** @param  \Closure(): Response  $send */
    private function send(string $baseUrl, string $operation, \Closure $send): Response
    {
        try {
            $response = $send();
        } catch (ConnectionException $exception) {
            throw T3ServerException::unreachable($baseUrl, $exception);
        }
        if (! $response->successful()) {
            $reason = $response->json('reason') ?? $response->json('code') ?? $response->json('error');

            throw T3ServerException::refused($baseUrl, $operation, $response->status(), is_string($reason) ? $reason : 'unknown');
        }

        return $response;
    }

    private function timestamp(string $baseUrl, string $operation, string $value): CarbonImmutable
    {
        try {
            return CarbonImmutable::parse($value);
        } catch (Throwable) {
            throw T3ServerException::malformed($baseUrl, $operation);
        }
    }
}
