<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Operations\OperationOutcome;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Instance;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use Carbon\CarbonImmutable;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Carbon;
use Illuminate\Support\Facades\Config;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Orbit\Extensions\Conn\Actions\AdmitConnSessionHoldAction;
use Orbit\Extensions\Conn\Actions\RevokeConnPairingsAction;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnPairing;
use Orbit\Extensions\Conn\Models\ConnProfileBinding;

/**
 * The sessions the Gateway holds for Nodes on registered host and container T3 servers ([Held sessions](/reference/conn#held-sessions)). A held session is a
 * held pairing: the Gateway minted its link and redeemed it itself. A Node reads its current one; the Gateway renews it, withdraws it
 * when it must end, and owes its revoke on the server until a revoke by its pairing id has covered it.
 */
final readonly class ConnHeldSessions
{
    public const string Kind = 'conn.session_hold';

    public function __construct(private ConnServerAccess $access) {}

    /** The session the Node may use now: held, not withdrawn or revoked, and not ended. */
    public function current(Node $node, ConnEnvironment $environment): ?ConnPairing
    {
        return ConnPairing::query()->where('node_id', $node->id)->where('conn_environment_id', $environment->id)->where('held', true)
            ->whereNotNull('session')->whereNull('withdrawn_at')->whereNull('revoked_at')->where('session_expires_at', '>', Carbon::now())
            ->latest('id')->first();
    }

    /**
     * Stops serving a held session and records that its revoke is owed. The caller holds the transaction; the server's next owed revoke
     * is admitted after its commit, and the next end of a Conn Operation on the server, its wake or the owed-work tick admits it while the
     * server cannot take it.
     */
    public function withdraw(ConnPairing $pairing): void
    {
        // The row as it is now, so a session stored after the caller read it is cleared too. One removed meanwhile, with an
        // unregistered server or a destroyed Instance, owes nothing here.
        $pairing = ConnPairing::query()->lockForUpdate()->find($pairing->id);
        if (! $pairing instanceof ConnPairing) {
            return;
        }
        $pairing->forceFill(['session' => null, 'withdrawn_at' => $pairing->withdrawn_at ?? Carbon::now()])->save();
        DB::afterCommit(static fn () => app(ConnOwedWork::class)->advance($pairing->conn_environment_id));
    }

    /**
     * The held sessions to renew: served, and ending within the margin. The hourly sweep and a wake or renewed Gateway session use it.
     *
     * @return Builder<ConnPairing>
     */
    public static function due(CarbonImmutable $now): Builder
    {
        return ConnPairing::query()->where('held', true)->whereNotNull('session')->whereNull('withdrawn_at')->whereNull('revoked_at')
            ->where('session_expires_at', '<', $now->addDays(ConnRenewalSweep::MarginDays));
    }

    /**
     * Admits the revoke of one withdrawn pairing by its id; a refusal waits for the server's next owed work. A pairing, Node or server
     * removed since the caller read it, as an unregister removes them, revokes nothing here: the unregister owes it.
     */
    public function revoke(ConnPairing $pairing): ?Operation
    {
        $node = Node::query()->find($pairing->node_id);
        $environment = ConnEnvironment::query()->find($pairing->conn_environment_id);
        if (! $node instanceof Node || ! $environment instanceof ConnEnvironment) {
            return null;
        }
        try {
            return app(RevokeConnPairingsAction::class)->execute($node, $environment, $node, $pairing->id);
        } catch (ResourceOperationException $error) {
            Log::info('conn.held_revoke_deferred', ['environment_id' => $environment->environment_id, 'pairing_id' => $pairing->id, 'error_code' => $error->errorCode]);

            return null;
        }
    }

    /** Withdraws every held session of the Node on the servers it no longer reaches. */
    public function withdrawUnreachable(Node $node): void
    {
        DB::transaction(function () use ($node): void {
            $pairings = ConnPairing::query()->where('node_id', $node->id)->where('held', true)->whereNull('withdrawn_at')->whereNull('revoked_at')
                ->with('environment.node')->lockForUpdate()->get();
            foreach ($pairings as $pairing) {
                if (! $this->access->allows($node, $pairing->environment)) {
                    $this->withdraw($pairing);
                }
            }
        });
    }

    /**
     * Before its Node row goes, withdraws each held session of the Node that is not settled and hands it to the Gateway Node, so the
     * row survives the delete and its revoke by pairing id still runs. A hold that still runs revokes at its end. The caller holds the
     * transaction; each server's next owed revoke is admitted after its commit, and each revoke's end or a wake admits the rest. With no
     * active Gateway Node nothing can revoke, so the rows go with the Node and the sessions stay valid on T3 until they end.
     */
    public function handOver(Node $node): void
    {
        $gateway = app(NodeAccessAuthorizer::class)->activeGatewayId();
        $pairings = ConnPairing::query()->where('node_id', $node->id)->where('held', true)
            ->where(static fn ($query) => $query->whereNull('revoked_at')->orWhereNotNull('withdrawn_at'))->lockForUpdate()->get();
        if ($pairings->isEmpty()) {
            return;
        }
        if ($gateway === null) {
            Log::warning('conn.held_handover_skipped', ['node_id' => $node->id, 'pairings' => $pairings->count()]);

            return;
        }
        foreach ($pairings as $pairing) {
            $pairing->forceFill(['node_id' => $gateway, 'session' => null, 'withdrawn_at' => $pairing->withdrawn_at ?? Carbon::now()])->save();
        }
        $environments = array_values(array_unique($pairings->map(static fn (ConnPairing $pairing): int => $pairing->conn_environment_id)->all()));
        DB::afterCommit(static function () use ($environments): void {
            foreach ($environments as $environment) {
                app(ConnOwedWork::class)->advance($environment);
            }
        });
    }

    /** Renews each held session on the server that ends within the margin; a wake and a renewed Gateway session call it. */
    public function renewDue(ConnEnvironment $environment, ?CarbonImmutable $now = null, bool $retryQueueFailure = false): void
    {
        $now ??= CarbonImmutable::now();
        // The admission checks each again under the server's lock, the Node's access too: one that lost it gets no new session, and
        // the sweep withdraws its old one.
        foreach (self::due($now)->where('conn_environment_id', $environment->id)->orderBy('id')->get() as $pairing) {
            $this->renew($pairing, $retryQueueFailure);
        }
    }

    public function renew(ConnPairing $pairing, bool $retryQueueFailure = false, bool $forProvenanceUpgrade = false): ?Operation
    {
        try {
            return app(AdmitConnSessionHoldAction::class)->renew($pairing, $forProvenanceUpgrade);
        } catch (ResourceOperationException $error) {
            if ($retryQueueFailure && $error->errorCode === 'swamp.start_enqueue_failed') {
                throw $error;
            }
            Log::info('conn.held_renewal_deferred', ['pairing_id' => $pairing->id, 'error_code' => $error->errorCode]);

            return null;
        }
    }

    /**
     * A new clone's server: hold a session for each Node of the creating Node's profile that reaches it, so the first attach is one read.
     * It runs only while the operator's switch is on.
     */
    public function preMint(Instance $instance, ConnEnvironment $environment): void
    {
        if (! Config::boolean('orbit.conn.held_session_premint')) {
            return;
        }
        $creator = Operation::query()->where('kind', 'instance.create')->where('target_type', 'instance')->where('target_id', $instance->id)
            ->oldest('id')->value('triggered_by');
        if (! is_string($creator) || preg_match('/\Anode:([1-9][0-9]*)\z/D', $creator, $match) !== 1) {
            return;
        }
        $profile = ConnProfileBinding::query()->where('node_id', (int) $match[1])->value('conn_profile_id');
        $ids = $profile === null ? [(int) $match[1]] : ConnProfileBinding::query()->where('conn_profile_id', $profile)->pluck('node_id')->all();
        foreach (Node::query()->whereIn('id', $ids)->orderBy('id')->get() as $node) {
            if (! $this->access->allows($node, $environment)) {
                continue;
            }
            try {
                app(AdmitConnSessionHoldAction::class)->hold($node, $environment);
            } catch (ResourceOperationException $error) {
                Log::info('conn.held_premint_deferred', ['environment_id' => $environment->environment_id, 'node_id' => $node->id, 'error_code' => $error->errorCode]);
            }
        }
    }

    /** Whether the hold that makes this pairing's session still runs. */
    public static function holding(int $pairing): bool
    {
        return Operation::query()->where('kind', self::Kind)->where('target_type', 'conn_pairing')->where('target_id', $pairing)
            ->whereNotIn('status', OperationStatus::terminalValues())->exists();
    }

    /**
     * A revoke's end settles the held pairings it named. One it covered no longer owes a revoke; an unmatched revoke of that one alone
     * proves nothing of it is left on the server, unless its hold ran at the revoke's admission: then the session may come after the
     * revoke read the server, so the pairing stays withdrawn and the hold's end revokes it again (issue 3540). Then the next owed revoke
     * on the server starts: one revoke holds a server at a time. An interrupted revoke, as a Gateway restart leaves one, is admitted again
     * by the same pairing ids; a failed one waits for the server's next owed work.
     */
    public function revoked(Operation $operation, OperationOutcome $outcome): void
    {
        $entries = ValidatedData::object($operation->input['intent'] ?? [])['pairings'] ?? [];
        $covered = array_map(static fn (mixed $entry): int => ValidatedData::integer(ValidatedData::object($entry)['id']), is_array($entries) ? array_values($entries) : []);
        $named = ValidatedData::integerList($operation->input['pairing_ids'] ?? []);
        $unmatched = $outcome->status !== OperationStatus::Succeeded && $outcome->errorCode === 'conn.revocation_unmatched';
        $holding = ValidatedData::integerList($operation->input['holding_pairing_ids'] ?? []);
        $environment = ValidatedData::integer($operation->input['conn_environment_id']);
        if ($outcome->status !== OperationStatus::Succeeded && ! $unmatched) {
            if ($outcome->status === OperationStatus::Interrupted) {
                DB::afterCommit(static fn () => app(ConnOwedWork::class)->advance($environment));
            }

            return;
        }
        DB::transaction(function () use ($operation, $covered, $named, $unmatched, $holding, $environment): void {
            $held = ConnPairing::query()->whereIn('id', $named)->where('conn_environment_id', $operation->input['conn_environment_id'])
                ->where('held', true)->lockForUpdate()->get();
            foreach ($held as $pairing) {
                if (in_array($pairing->id, $covered, true) && (! $unmatched || ($covered === [$pairing->id] && ! in_array($pairing->id, $holding, true)))) {
                    $pairing->forceFill(['session' => null, 'withdrawn_at' => null, 'revoked_at' => $pairing->revoked_at ?? Carbon::now()])->save();
                }
            }
            DB::afterCommit(static fn () => app(ConnOwedWork::class)->advance($environment));
        });
    }

    /** Admits the revoke of the server's next owed held session, if any. One whose hold still runs waits: the hold's end revokes it. */
    public function revokeNext(int $environment): ?Operation
    {
        $owed = ConnPairing::query()->where('conn_environment_id', $environment)->where('held', true)->whereNotNull('withdrawn_at')
            ->where(static fn ($query) => $query->whereNull('session_expires_at')->orWhere('session_expires_at', '>', Carbon::now())->orWhereNotNull('extending_at'))
            ->whereNotIn('id', Operation::query()->where('kind', self::Kind)->where('target_type', 'conn_pairing')
                ->whereNotIn('status', OperationStatus::terminalValues())->select('target_id'))->orderBy('id')->first();

        return $owed instanceof ConnPairing ? $this->revoke($owed) : null;
    }

    /**
     * A withdrawn session past its end owes nothing: T3 refuses it already. One whose end is unknown, as a hold of unknown outcome
     * leaves it, may never end, so it owes its revoke until a revoke by its pairing id covers it. So does one with an extension in
     * flight or of unknown outcome: the server may have moved its end (/reference/conn#session-lifetimes).
     */
    public function settleEnded(CarbonImmutable $now): void
    {
        ConnPairing::query()->where('held', true)->whereNotNull('withdrawn_at')->whereNull('extending_at')->where('session_expires_at', '<=', $now)
            ->update(['session' => null, 'withdrawn_at' => null, 'revoked_at' => $now]);
    }
}
