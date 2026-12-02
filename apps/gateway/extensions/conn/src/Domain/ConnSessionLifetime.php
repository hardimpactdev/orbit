<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use Carbon\CarbonImmutable;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\Log;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnOwedGatewayRevoke;
use Orbit\Extensions\Conn\Models\ConnPairing;

/**
 * The until-revoked lifetime of the sessions Orbit keeps on a Conn Server ([Session lifetimes](/reference/conn#session-lifetimes)).
 * A server that passes the `/health` gate extends the Gateway session and the held sessions in place, so no device pairs again. A
 * peer-link session is never extended: its holder keeps the date it stored and drops the link then. A refusal keeps the session dated, and the hourly renewal keeps renewing it.
 */
final readonly class ConnSessionLifetime
{
    /** The one lifetime value Orbit sends: the server stores it as its about 10-year cap and still answers a date. */
    public const string UntilRevoked = 'until-revoked';

    /** The first Conn Server release that takes `until-revoked` and `extend`. */
    public const string MinimumVersion = '0.5.0';

    /** A session that ends later than this many days from now is long-lived: it is neither renewed nor extended. */
    public const int LongLivedDays = 365;

    /** The Conn Server 0.5.0 route that revokes the bearer's own session; `/api/auth/clients/revoke` refuses the caller's own. */
    public const string SelfRevokeRoute = '/api/auth/logout';

    /** The subject of a session redeemed from a pairing link, as every held session is. */
    private const string HeldSubject = 'one-time-token';

    /** What `extend` answers for a session the server no longer has. */
    private const string Gone = 'gone';

    /** The server answered `extend` with a refusal, so the session keeps its end. */
    private const string Refused = 'refused';

    public function __construct(private ConnServerLifetimes $server) {}

    public static function longLived(): CarbonImmutable
    {
        return CarbonImmutable::now()->addDays(self::LongLivedDays);
    }

    /** At a server's start or wake: extends each dated session Orbit keeps there. A server that fails the gate keeps them dated. */
    public function migrate(ConnEnvironment $environment): void
    {
        $environment = $environment->fresh();
        if (! $environment instanceof ConnEnvironment || ! $environment->admin_session_expires_at->isFuture() || ! $this->server->untilRevoked($environment->url)) {
            return;
        }
        $longLived = self::longLived();
        if ($environment->admin_session_expires_at->lt($longLived)
            && (($expires = $this->extend($environment, $environment->admin_session, null, 'admin')) instanceof CarbonImmutable || $expires === self::Gone)) {
            // Only the session it extended: a renewal recorded meanwhile keeps its own end. A session the server no longer has has
            // ended, so the Instance's renewal issues a new one and a host server registers again.
            ConnEnvironment::query()->whereKey($environment->id)->where('admin_session_expires_at', $environment->admin_session_expires_at)
                ->update(['admin_session_expires_at' => $expires === self::Gone ? Carbon::now() : $expires]);
        }
        $held = ConnPairing::query()->where('conn_environment_id', $environment->id)->where('held', true)->whereNotNull('session')
            ->whereNull('withdrawn_at')->whereNull('revoked_at')->where('session_expires_at', '>', Carbon::now())->where('session_expires_at', '<', $longLived)->get();
        foreach ($held as $pairing) {
            // Marked before the call: a withdrawal meanwhile, or a crash, then keeps an end the server may have moved from being
            // settled at its earlier date. A served session stays served while it is marked.
            if (ConnPairing::query()->whereKey($pairing->id)->whereNull('revoked_at')->update(['extending_at' => Carbon::now()]) === 0) {
                continue;
            }
            $expires = $this->extend($environment, (string) $pairing->session, null, 'held');
            // Only a session no revoke covered yet: a withdrawn one still owes its revoke, now until its real end.
            $unsettled = ConnPairing::query()->whereKey($pairing->id)->whereNull('revoked_at');
            if ($expires instanceof CarbonImmutable) {
                $unsettled->update(['session_expires_at' => $expires, 'extending_at' => null]);
            } elseif ($expires === self::Gone) {
                // Nothing of it is left to renew or revoke; the Node's next read holds a new session.
                $unsettled->update(['session' => null, 'withdrawn_at' => null, 'revoked_at' => Carbon::now(), 'extending_at' => null]);
            } elseif ($expires === self::Refused) {
                $unsettled->update(['extending_at' => null]);
            } else {
                // The server may have moved the end. A withdrawn session's end is now unknown, so it owes its revoke until a revoke by
                // its pairing id covers it. A served one keeps its mark, so its later withdrawal is never settled by date either.
                (clone $unsettled)->whereNotNull('withdrawn_at')->update(['session_expires_at' => null, 'extending_at' => null]);
            }
        }
    }

    /**
     * Revokes what an unregistered host server still holds of the Gateway, once the server passes the gate; until then it stays owed.
     * First the held sessions the row names, with the kept admin session, then that session itself. After the gate it reads the row
     * fresh, and before the logout it checks for a holder, then logs out at once with no transaction open, so a registration with the
     * same bearer that commits meanwhile leaves no logout to send. Such a registration never drops the held revokes: they run first.
     */
    public function revokeOwed(ConnOwedGatewayRevoke $owed): bool
    {
        // The kept session ended, so the server refuses it already, and nothing is left that could revoke the held sessions.
        if (! $owed->admin_session_expires_at->isFuture()) {
            if (($owed->held_labels ?? []) !== []) {
                Log::warning('conn.held_owed_revoke_lapsed', ['environment_id' => $owed->environment_id, 'held_sessions' => count($owed->held_labels ?? [])]);
            }
            $owed->delete();

            return true;
        }
        if (! $this->server->untilRevoked($owed->url)) {
            return false;
        }
        // A registration that committed during the gate deleted the row.
        $owed = ConnOwedGatewayRevoke::query()->whereKey($owed->id)->first();
        if (! $owed instanceof ConnOwedGatewayRevoke) {
            return true;
        }
        try {
            $this->revokeHeld($owed);
            // A server registered again with the same bearer uses this session, so its logout is no longer owed; never send it.
            if (! ConnEnvironment::query()->get()->contains(fn (ConnEnvironment $environment): bool => hash_equals($environment->admin_session, $owed->admin_session))) {
                $this->server->revokeSelf($owed->url, $owed->admin_session);
            }
        } catch (T3ServerException $error) {
            // A 401: an earlier logout revoked it already, or the server no longer has it, so it can revoke nothing more.
            if ($error->errorCode !== 'conn.session_rejected') {
                Log::warning('conn.gateway_revoke_failed', ['environment_id' => $owed->environment_id, 'error_code' => $error->errorCode]);

                return false;
            }
            if (($owed->held_labels ?? []) !== []) {
                Log::warning('conn.held_owed_revoke_lapsed', ['environment_id' => $owed->environment_id, 'held_sessions' => count($owed->held_labels ?? [])]);
            }
        }
        $owed->delete();

        return true;
    }

    /**
     * Revokes each held session the row names that the server still has, matched by its exact label as a revoke by pairing id matches
     * it, then records that none is owed. A failed call throws and leaves every label owed; the next try lists the server again.
     */
    private function revokeHeld(ConnOwedGatewayRevoke $owed): void
    {
        $labels = $owed->held_labels ?? [];
        if ($labels === []) {
            return;
        }
        foreach ($this->server->clients($owed->url, $owed->admin_session) as $client) {
            if (! $client['current'] && $client['subject'] === self::HeldSubject && in_array($client['label'], $labels, true)) {
                $this->server->revokeClient($owed->url, $owed->admin_session, $client['session_id']);
            }
        }
        $owed->forceFill(['held_labels' => null])->save();
    }

    /**
     * The new end, Gone for a session the server no longer has, Refused for one the server answered it keeps dated, or null when the
     * outcome is unknown: the server was unreachable, timed out, failed or answered unreadably, so it may have moved the end. The gate
     * already proved the server takes `extend`, so its 404 means the session is gone, not an old server.
     *
     * @return CarbonImmutable|self::Gone|self::Refused|null
     */
    private function extend(ConnEnvironment $environment, string $bearer, ?string $sessionId, string $session): CarbonImmutable|string|null
    {
        try {
            return $this->server->extend($environment->url, $bearer, $sessionId);
        } catch (T3ServerException $error) {
            $status = $error->details['status'] ?? null;
            $context = ['environment_id' => $environment->environment_id, 'session' => $session, 'error_code' => $error->errorCode, 'status' => $status];
            if ($status === 404) {
                Log::info('conn.session_extend_gone', $context);

                return self::Gone;
            }
            // 409 operation_forbidden: a T3-carried session, which its signed token bounds; it stays dated and renewed. Anything else,
            // as a 400 invalid_session_ttl, is an error to report; the session stays dated meanwhile.
            Log::log($status === 409 ? 'info' : 'error', 'conn.session_extend_refused', [...$context, 'reason' => $error->details['reason'] ?? null]);

            return is_int($status) && $status < 500 ? self::Refused : null;
        }
    }
}
