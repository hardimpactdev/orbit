<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Models\Operation;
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

    /** The first Conn Server release that records the Orbit-held provenance a hold asks for with `orbitHeld: true`. */
    public const string OrbitHeldVersion = '0.7.1';

    /** The subject of a session redeemed from a pairing link without Orbit-held provenance, as every held session before 0.7.1 is. */
    public const string PairedSubject = 'one-time-token';

    /** The subject a Conn Server from 0.7.1 gives a session a hold redeemed with `orbitHeld: true`. */
    public const string OrbitHeldSubject = 'orbit-held-session';

    /** The subjects a held session can have; a revoke of one by its label matches either. */
    public const array HeldSubjects = [self::PairedSubject, self::OrbitHeldSubject];

    /** What `extend` answers for a session the server no longer has. */
    private const string Gone = 'gone';

    /** The server answered `extend` with a refusal, so the session keeps its end. */
    private const string Refused = 'refused';

    public function __construct(private ConnServerLifetimes $server, private ConnHeldSessions $held) {}

    public static function longLived(): CarbonImmutable
    {
        return CarbonImmutable::now()->addDays(self::LongLivedDays);
    }

    /**
     * At a server's start or wake: extends each dated session Orbit keeps there, then, on a Conn Server from 0.7.1, gives each held
     * session its Orbit-held provenance and admits a renewal, at most `$renewals`, for each session held before. A server that fails
     * the gate keeps them as they are.
     *
     * @return list<int> the provenance renewals it admitted
     */
    public function migrate(ConnEnvironment $environment, int $renewals = PHP_INT_MAX): array
    {
        $admitted = [];
        foreach ($this->migrateCandidates($environment) as $pairing) {
            if (count($admitted) < $renewals && ($operation = $this->held->renew($pairing, forProvenanceUpgrade: true)) instanceof Operation) {
                $admitted[] = $operation->id;
            }
        }

        return $admitted;
    }

    /**
     * Migrates the server as `migrate` does, but admits no renewal: it returns the served held sessions a provenance renewal would
     * replace, by id, so the hourly sweep orders them across servers.
     *
     * @return list<ConnPairing>
     */
    public function migrateCandidates(ConnEnvironment $environment): array
    {
        $environment = $environment->fresh();
        if (! $environment instanceof ConnEnvironment || ! $environment->admin_session_expires_at->isFuture()) {
            return [];
        }
        $version = $this->server->connServerVersion($environment->url);
        if ($version === null || ! self::atLeast($version, self::MinimumVersion)) {
            return [];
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

        return self::atLeast($version, self::OrbitHeldVersion) ? $this->provenanceCandidates($environment) : [];
    }

    /**
     * Whether a Conn Server release is at least `$minimum`, a plain release, by SemVer: a prerelease comes before its release, so
     * `0.7.1-rc.1` is below `0.7.1` and `0.7.2-rc.1` above it. Build metadata (`+…`) does not order, so `0.7.1+build.7` is `0.7.1`.
     */
    public static function atLeast(string $version, string $minimum): bool
    {
        $version = explode('+', $version, 2)[0];
        if (preg_match('/\A(\d+)\.(\d+)\.(\d+)(-.+)?\z/D', $version, $parts) !== 1 || preg_match('/\A(\d+)\.(\d+)\.(\d+)\z/D', $minimum, $floor) !== 1) {
            return false;
        }
        $order = [(int) $parts[1], (int) $parts[2], (int) $parts[3]] <=> [(int) $floor[1], (int) $floor[2], (int) $floor[3]];

        return $order > 0 || ($order === 0 && ($parts[4] ?? '') === '');
    }

    /**
     * Gives each served held session on a Conn Server from 0.7.1 its Orbit-held provenance. The server's client list says which it
     * has: an `orbit-held-session` is marked `orbit_held`, and a `one-time-token`, held before the server took `orbitHeld`, is
     * returned for a renewal however far its end, which withdraws and revokes the old one. A session the list does not name is left
     * as it is. A list the Gateway cannot read changes nothing.
     *
     * @return list<ConnPairing>
     */
    private function provenanceCandidates(ConnEnvironment $environment): array
    {
        $unmarked = ConnPairing::query()->where('conn_environment_id', $environment->id)->where('held', true)->where('orbit_held', false)
            ->whereNotNull('session')->whereNull('withdrawn_at')->whereNull('revoked_at')->where('session_expires_at', '>', Carbon::now())->orderBy('id')->get();
        if ($unmarked->isEmpty()) {
            return [];
        }
        try {
            $clients = $this->server->clients($environment->url, $environment->admin_session);
        } catch (T3ServerException $error) {
            Log::warning('conn.held_provenance_unread', ['environment_id' => $environment->environment_id, 'error_code' => $error->errorCode]);

            return [];
        }
        $subjects = [];
        foreach ($clients as $client) {
            if (! $client['current'] && $client['label'] !== null) {
                $subjects[$client['label']][] = $client['subject'];
            }
        }
        $candidates = [];
        foreach ($unmarked as $pairing) {
            $found = $subjects[$pairing->client_label] ?? [];
            if (in_array(self::OrbitHeldSubject, $found, true)) {
                ConnPairing::query()->whereKey($pairing->id)->where('orbit_held', false)->update(['orbit_held' => true]);
            } elseif (in_array(self::PairedSubject, $found, true)) {
                $candidates[] = $pairing;
            }
        }

        return $candidates;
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
        // One write takes the claim and sets the mark, so no earlier attempt clears the mark between the two: the call below always
        // runs while the mark is set. Whether this attempt raised it decides whether its refusal may clear it.
        $raised = DB::transaction(static function () use ($pairing, $claim): ?bool {
            $locked = ConnPairing::query()->lockForUpdate()->whereNull('revoked_at')->find($pairing->id);
            if (! $locked instanceof ConnPairing) {
                return null;
            }
            $raised = $locked->extending_at === null;
            $locked->forceFill(['extending_at' => $locked->extending_at ?? Carbon::now(), 'extend_claim' => $claim])->save();

            return $raised;
        });
        if ($raised === null) {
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
            return $this->lapseUnlessReplaced($owed->id);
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
            // A 401 on the kept session: the server no longer has it, so nothing it could revoke or log out is left, unless the server
            // was registered again meanwhile, as a replacement whose cleanup revoked the kept session. Then the labels stay owed and
            // the next run revokes them with that registration's session.
            if ($error->errorCode === 'conn.session_rejected' && $live === null) {
                return $this->lapseUnlessReplaced($owed->id);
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
            if (! $client['current'] && in_array($client['subject'], self::HeldSubjects, true) && in_array($client['label'], $labels, true)) {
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

    /**
     * Drops an owed row whose kept session can revoke nothing more, in one transaction that locks the row and the server's
     * registration: a registration that committed meanwhile keeps the row and its labels owed for the next run, which revokes them
     * with that registration's session.
     */
    private function lapseUnlessReplaced(int $id): bool
    {
        return DB::transaction(function () use ($id): bool {
            $owed = ConnOwedGatewayRevoke::query()->lockForUpdate()->find($id);
            if (! $owed instanceof ConnOwedGatewayRevoke) {
                return true;
            }
            $replacement = ConnEnvironment::query()->where('environment_id', $owed->environment_id)->lockForUpdate()->first();
            if ($replacement instanceof ConnEnvironment && $replacement->admin_session_expires_at->isFuture()) {
                return false;
            }
            $this->lapse($owed);
            $owed->delete();

            return true;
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
