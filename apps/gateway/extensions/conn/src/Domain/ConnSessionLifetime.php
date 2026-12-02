<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use Carbon\CarbonImmutable;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Str;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnOwedGatewayRevoke;
use Orbit\Extensions\Conn\Models\ConnPairing;
use SensitiveParameter;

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
            $this->extendHeld($environment, $pairing);
        }
    }

    /**
     * Extends one held session. The pairing is marked with `extending_at` before the call, so a withdrawal meanwhile, or a crash,
     * keeps an end the server may have moved from being settled at its earlier date; a served session stays served while marked.
     * Each attempt takes the claim, and only the attempt that holds it may clear the mark. A refusal clears it only when this attempt
     * raised it: an earlier attempt whose answer was lost may have moved the end. Only a session no revoke covered yet changes; a
     * withdrawn one still owes its revoke, then until its real end.
     */
    private function extendHeld(ConnEnvironment $environment, ConnPairing $pairing): void
    {
        $claim = (string) Str::uuid();
        $unsettled = static fn (): Builder => ConnPairing::query()->whereKey($pairing->id)->whereNull('revoked_at');
        $mine = static fn (): Builder => $unsettled()->where('extend_claim', $claim);
        $raised = $unsettled()->whereNull('extending_at')->update(['extending_at' => Carbon::now(), 'extend_claim' => $claim]) === 1;
        if (! $raised && $unsettled()->update(['extend_claim' => $claim]) === 0) {
            return;
        }
        $expires = $this->extend($environment, (string) $pairing->session, null, 'held');
        if ($expires instanceof CarbonImmutable) {
            // The latest end the server gave, later than one an earlier attempt moved it to. A withdrawn session of unknown end
            // keeps that: it owes its revoke until a revoke covers it.
            $unsettled()->where('session_expires_at', '<', $expires)->update(['session_expires_at' => $expires]);
            $mine()->update(['extending_at' => null, 'extend_claim' => null]);
        } elseif ($expires === self::Gone) {
            // Nothing of it is left to renew or revoke; the Node's next read holds a new session.
            $unsettled()->update(['session' => null, 'withdrawn_at' => null, 'revoked_at' => Carbon::now(), 'extending_at' => null, 'extend_claim' => null]);
        } elseif ($expires === self::Refused) {
            $mine()->update($raised ? ['extending_at' => null, 'extend_claim' => null] : ['extend_claim' => null]);
        } else {
            // The server may have moved the end. A withdrawn session's end is now unknown, so it owes its revoke until a revoke by
            // its pairing id covers it. A served one keeps its mark, so its later withdrawal is never settled by date either.
            $unsettled()->whereNotNull('withdrawn_at')->update(['session_expires_at' => null, 'extending_at' => null, 'extend_claim' => null]);
            $mine()->update(['extend_claim' => null]);
        }
    }

    /**
     * Revokes what an unregistered host server still holds of the Gateway, once the server passes the gate; until then it stays owed.
     * First the held sessions the row names, then the kept admin session itself. When the server is registered again, its current
     * admin session revokes the held sessions, so a cleanup that ended the kept session strands none. No transaction or lock spans a
     * network call: the logout is claimed in one transaction that finds no registered server and no other owed row using the
     * bearer, and a registration with that bearer is refused once the claim is recorded ([Unregister a host server](/reference/conn#unregister-a-host-server)).
     */
    public function revokeOwed(ConnOwedGatewayRevoke $owed): bool
    {
        $live = ConnEnvironment::query()->where('environment_id', $owed->environment_id)->first();
        $live = $live instanceof ConnEnvironment && $live->admin_session_expires_at->isFuture() ? $live : null;
        $url = $live->url ?? $owed->url;
        // The kept session ended and no registration of the server has one: nothing is left that could revoke the held sessions.
        if ($live === null && ! $owed->admin_session_expires_at->isFuture()) {
            $this->lapse($owed);
            $owed->delete();

            return true;
        }
        if (! $this->server->untilRevoked($url)) {
            return false;
        }
        // A registration that committed during the gate deleted the row.
        $owed = ConnOwedGatewayRevoke::query()->whereKey($owed->id)->first();
        if (! $owed instanceof ConnOwedGatewayRevoke) {
            return true;
        }
        try {
            $this->revokeHeld($owed, $url, $live->admin_session ?? $owed->admin_session);
        } catch (T3ServerException $error) {
            // A 401 on the kept session: the server no longer has it, so nothing it could revoke or log out is left.
            if ($error->errorCode === 'conn.session_rejected' && $live === null) {
                $this->lapse($owed);
                $owed->delete();

                return true;
            }
            Log::warning('conn.gateway_revoke_failed', ['environment_id' => $owed->environment_id, 'error_code' => $error->errorCode]);

            return false;
        }
        $claim = $this->claimLogout($owed->id);
        if ($claim !== 'logout') {
            return $claim === 'done';
        }
        try {
            $this->server->revokeSelf($url, $owed->admin_session);
        } catch (T3ServerException $error) {
            // A 401: an earlier logout revoked it already, or the server no longer has it. Any other failure keeps the claim, so no
            // registration takes the bearer whose logout may have gone through.
            if ($error->errorCode !== 'conn.session_rejected') {
                Log::warning('conn.gateway_revoke_failed', ['environment_id' => $owed->environment_id, 'error_code' => $error->errorCode]);

                return false;
            }
        }
        $owed->delete();

        return true;
    }

    /**
     * Revokes each held session the row names that the server still has, matched by its exact label as a revoke by pairing id matches
     * it, with `$bearer`. Then it drops the labels it covered; one an unregister added meanwhile stays owed. A failed list or revoke
     * throws and leaves every label owed: the next try lists the server again.
     */
    private function revokeHeld(ConnOwedGatewayRevoke $owed, string $url, #[SensitiveParameter] string $bearer): void
    {
        $labels = $owed->held_labels ?? [];
        if ($labels === []) {
            return;
        }
        foreach ($this->server->clients($url, $bearer) as $client) {
            if (! $client['current'] && $client['subject'] === self::HeldSubject && in_array($client['label'], $labels, true)) {
                $this->server->revokeClient($url, $bearer, $client['session_id']);
            }
        }
        DB::transaction(static function () use ($owed, $labels): void {
            $row = ConnOwedGatewayRevoke::query()->lockForUpdate()->find($owed->id);
            if ($row instanceof ConnOwedGatewayRevoke) {
                $left = array_values(array_diff($row->held_labels ?? [], $labels));
                $row->forceFill(['held_labels' => $left === [] ? null : $left])->save();
            }
        });
    }

    /**
     * Decides in one transaction whether this row logs its bearer out: `logout` records the claim, `done` deletes a row that owes no
     * logout, `pending` keeps a row that an unregister gave new held labels. A registered server that uses the bearer, or another
     * owed row with it, means no logout from this row; that row logs it out after its own held revokes.
     *
     * @return 'logout'|'done'|'pending'
     */
    private function claimLogout(int $id): string
    {
        return DB::transaction(static function () use ($id): string {
            $owed = ConnOwedGatewayRevoke::query()->lockForUpdate()->find($id);
            if (! $owed instanceof ConnOwedGatewayRevoke) {
                return 'done';
            }
            if (($owed->held_labels ?? []) !== []) {
                return 'pending';
            }
            // Sessions are stored encrypted, so only the decrypted rows compare.
            if (! $owed->admin_session_expires_at->isFuture()
                || ConnEnvironment::query()->get()->contains(static fn (ConnEnvironment $row): bool => hash_equals($row->admin_session, $owed->admin_session))
                || ConnOwedGatewayRevoke::query()->whereKeyNot($owed->id)->get()->contains(static fn (ConnOwedGatewayRevoke $row): bool => hash_equals($row->admin_session, $owed->admin_session))) {
                $owed->delete();

                return 'done';
            }
            $owed->forceFill(['logout_started_at' => $owed->logout_started_at ?? Carbon::now()])->save();

            return 'logout';
        });
    }

    private function lapse(ConnOwedGatewayRevoke $owed): void
    {
        if (($owed->held_labels ?? []) !== []) {
            Log::warning('conn.held_owed_revoke_lapsed', ['environment_id' => $owed->environment_id, 'held_sessions' => count($owed->held_labels ?? [])]);
        }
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
