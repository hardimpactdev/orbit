<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Operations\OperationStatus;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use Carbon\CarbonImmutable;
use Illuminate\Database\Eloquent\Builder;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnPairing;

/**
 * The hourly care of held sessions ([Held sessions](/reference/conn#held-sessions)). No device takes part. It withdraws a session whose
 * Node lost its grant, renews each session within the margin of its end, also on servers no device uses, and admits each owed revoke
 * while its server runs. On a server that runs Conn Server 0.7.1 or later, it gives each held session its Orbit-held provenance and
 * replaces one held before ([Session lifetimes](/reference/conn#session-lifetimes)). A host server always counts as running. A
 * sleeping Instance is skipped; its wake renews its sessions.
 */
final readonly class ConnHeldSessionSweep
{
    /** Clones made on one day reach the margin in the same hour; one tick renews at most this many. */
    public const int PerTick = 20;

    public function __construct(private ConnHeldSessions $held, private ConnServerAccess $access, private ConnSessionLifetime $lifetimes) {}

    /** @return list<int> the Operation ids it admitted */
    public function run(?CarbonImmutable $now = null): array
    {
        $now ??= CarbonImmutable::now();
        $admitted = [];
        $served = ConnPairing::query()->where('held', true)->whereNull('withdrawn_at')->whereNull('revoked_at')->get();
        $nodes = Node::query()->whereIn('id', $served->pluck('node_id')->unique()->all())->get()->keyBy('id');
        $environments = ConnEnvironment::query()->with('node')->whereIn('id', $served->pluck('conn_environment_id')->unique()->all())->get()->keyBy('id');
        foreach ($served as $pairing) {
            // A server unregistered since the reads took its pairings with it: it may be missing from them, and withdraw() then
            // finds no row. Its revoke is the unregister's.
            $node = $nodes->get($pairing->node_id);
            $environment = $environments->get($pairing->conn_environment_id);
            if ($node instanceof Node && $environment instanceof ConnEnvironment && ! $this->access->allows($node, $environment)) {
                DB::transaction(fn () => $this->held->withdraw($pairing));
            }
        }
        $open = Operation::query()->where('kind', ConnHeldSessions::Kind)->whereNotIn('status', OperationStatus::terminalValues())->get()
            ->map(static fn (Operation $operation): string => ValidatedData::integer($operation->input['caller_node_id']).':'.ValidatedData::integer($operation->input['conn_environment_id']))->flip();
        $due = $this->running(ConnHeldSessions::due($now))->orderBy('session_expires_at')->orderBy('id')->get();
        // A session whose last renewal failed goes after the others, so failing ones never take every slot from healthy ones. A due
        // session's every renewal failed: a success withdraws it.
        $failed = Operation::query()->where('kind', ConnHeldSessions::Kind)->whereIn('status', [OperationStatus::Failed->value, OperationStatus::Interrupted->value, OperationStatus::Cancelled->value])
            ->whereIn('input->renews_pairing_id', $due->modelKeys())->get()
            ->map(static fn (Operation $operation): int => ValidatedData::integer($operation->input['renews_pairing_id']))->flip();
        $due = $due->sortBy(static fn (ConnPairing $pairing): int => $failed->has($pairing->id) ? 1 : 0)->values();
        foreach ($due as $pairing) {
            if (count($admitted) >= self::PerTick) {
                break;
            }
            if (! $open->has($pairing->node_id.':'.$pairing->conn_environment_id) && ($operation = $this->held->renew($pairing)) instanceof Operation) {
                $admitted[] = $operation->id;
            }
        }
        // A server upgraded to Conn Server 0.7.1 without registering again: its held sessions get their Orbit-held provenance, and a
        // session held before is replaced, within what is left of this tick's renewals. Across servers, a session whose last
        // provenance renewal failed goes after the others, as above, so failing ones never take every slot from healthy ones. A tick
        // whose renewals are spent reads no server for it.
        $unmarked = count($admitted) >= self::PerTick ? collect() : $this->running(ConnPairing::query()->where('held', true)->where('orbit_held', false)->whereNotNull('session')
            ->whereNull('withdrawn_at')->whereNull('revoked_at'))->orderBy('conn_environment_id')->pluck('conn_environment_id')->unique();
        $candidates = [];
        foreach ($unmarked as $id) {
            $environment = ConnEnvironment::query()->find(ValidatedData::integer($id));
            if ($environment instanceof ConnEnvironment) {
                array_push($candidates, ...$this->lifetimes->migrateCandidates($environment));
            }
        }
        $candidates = collect($candidates);
        $failedUpgrades = Operation::query()->where('kind', ConnHeldSessions::Kind)->whereIn('status', [OperationStatus::Failed->value, OperationStatus::Interrupted->value, OperationStatus::Cancelled->value])
            ->where('input->provenance_upgrade', true)->whereIn('input->renews_pairing_id', $candidates->map(static fn (ConnPairing $pairing): int => $pairing->id)->all())->get()
            ->map(static fn (Operation $operation): int => ValidatedData::integer($operation->input['renews_pairing_id']))->flip();
        $candidates = $candidates->sortBy([static fn (ConnPairing $a, ConnPairing $b): int => [$failedUpgrades->has($a->id) ? 1 : 0, $a->id] <=> [$failedUpgrades->has($b->id) ? 1 : 0, $b->id]]);
        foreach ($candidates as $pairing) {
            if (count($admitted) >= self::PerTick) {
                break;
            }
            if (($operation = $this->held->renew($pairing, forProvenanceUpgrade: true)) instanceof Operation) {
                $admitted[] = $operation->id;
            }
        }
        // A session past its end needs no revoke; the server refuses it already. Each revoke's end starts the next one on its server.
        $this->held->settleEnded($now);
        $owed = $this->running(ConnPairing::query()->where('held', true)->whereNotNull('withdrawn_at'))->pluck('conn_environment_id')->unique();
        foreach ($owed as $environment) {
            if (($operation = $this->held->revokeNext(ValidatedData::integer($environment))) instanceof Operation) {
                $admitted[] = $operation->id;
            }
        }

        return $admitted;
    }

    /**
     * @param  Builder<ConnPairing>  $query
     * @return Builder<ConnPairing>
     */
    private function running(Builder $query): Builder
    {
        return $query->whereHas('environment', static fn (Builder $environment) => $environment->where(static fn (Builder $server) => $server
            ->whereNull('instance_id')
            ->orWhere(static fn (Builder $container) => $container
                ->whereHas('instance', static fn (Builder $instance) => $instance->where('status', '!=', InstanceState::Removing->value))
                ->whereDoesntHave('instance.runtime', static fn (Builder $runtime) => $runtime->where('power_state', InstanceRuntimePowerState::Stopped->value)))));
    }
}
