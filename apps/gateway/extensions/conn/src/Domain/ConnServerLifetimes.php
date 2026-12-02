<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use Carbon\CarbonImmutable;
use SensitiveParameter;

/**
 * The Conn Server's session lifetime calls ([Session lifetimes](/reference/conn#session-lifetimes)) and the client session calls that
 * an unregistered host server's owed revoke uses ([Unregister a host server](/reference/conn#unregister-a-host-server)). Every method throws
 * T3ServerException when the server is unreachable or refuses the call.
 */
interface ConnServerLifetimes
{
    /** GET /health: whether the server is a Conn Server that takes `until-revoked`. A TypeScript T3 server or an older one does not. */
    public function untilRevoked(string $baseUrl): bool;

    /**
     * GET /health: the Conn Server's release with any prerelease, as `0.7.1` or `0.7.1-rc.1` but never build metadata, or null when the server is no Conn Server, answers no release, or fails the
     * call. It never throws.
     */
    public function connServerVersion(string $baseUrl): ?string;

    /** POST /api/auth/clients/extend: the new end of the bearer's own session, or with `$sessionId` of that session. */
    public function extend(string $baseUrl, #[SensitiveParameter] string $bearer, ?string $sessionId = null): CarbonImmutable;

    /** POST /api/auth/logout: revokes the bearer's own session. */
    public function revokeSelf(string $baseUrl, #[SensitiveParameter] string $bearer): void;

    /**
     * GET /api/auth/clients: the server's client sessions, as the bearer's `access:read` sees them.
     *
     * @return list<array{session_id: string, subject: string, label: ?string, current: bool}>
     */
    public function clients(string $baseUrl, #[SensitiveParameter] string $bearer): array;

    /** POST /api/auth/clients/revoke: revokes another session; false when the server no longer had it. */
    public function revokeClient(string $baseUrl, #[SensitiveParameter] string $bearer, string $sessionId): bool;
}
