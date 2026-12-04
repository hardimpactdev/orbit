<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Actions;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Instances\InstanceRuntimePowerState;
use App\Domain\Instances\InstanceState;
use App\Domain\Integrations\IntegrationAvailability;
use App\Domain\Nodes\NodeAccessAuthorizer;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\SwampDispatch;
use App\Models\Node;
use App\Models\Operation;
use Carbon\CarbonImmutable;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Str;
use Orbit\Extensions\Conn\Domain\ConnHeldSessions;
use Orbit\Extensions\Conn\Domain\ConnRenewalSweep;
use Orbit\Extensions\Conn\Domain\ConnServerAccess;
use Orbit\Extensions\Conn\Domain\ConnSessionLifetime;
use Orbit\Extensions\Conn\Domain\RustConnOperations;
use Orbit\Extensions\Conn\Models\ConnEnvironment;
use Orbit\Extensions\Conn\Models\ConnPairing;

/**
 * Admits `conn.session_hold`: the Gateway pairs itself for one Node on a registered host or container T3 server and keeps the session
 * ([Held sessions](/reference/conn#held-sessions)). The server row lock orders every admission for that server, so concurrent first
 * reads of one Node start one Operation: the later read finds the open one and returns it.
 */
final readonly class AdmitConnSessionHoldAction
{
    public function __construct(private StartOperationAction $operations, private NodeAccessAuthorizer $nodes, private ConnHeldSessions $held, private ConnServerAccess $access) {}

    /** The Node's current held session, else its open hold Operation, else a new one. */
    public function hold(Node $node, ConnEnvironment $environment): ConnPairing|Operation
    {
        return $this->admit($environment->id, $node, null, false) ?? throw new ResourceOperationException('http.404', 'Resource not found.', 404);
    }

    /**
     * A renewal of a held session that nears its end; its projection withdraws the session it renews. Under the server's lock it reads
     * and locks the pairing again, so a session withdrawn, settled, renewed or removed with an unregistered server since the caller
     * read it renews nothing, nor one whose Node lost its access to the server. A provenance renewal replaces a session held before
     * the server recorded Orbit-held provenance, however far its end; it admits nothing while a hold of the Node runs, nor for a
     * session that such a renewal made, so a server that still gives no provenance is not renewed again and again.
     */
    public function renew(ConnPairing $current, bool $forProvenanceUpgrade = false): ?Operation
    {
        $operation = $this->admit($current->conn_environment_id, null, $current->id, $forProvenanceUpgrade);

        return $operation instanceof Operation ? $operation : null;
    }

    private function admit(int $environmentId, ?Node $node, ?int $renewsId, bool $provenance): ConnPairing|Operation|null
    {
        IntegrationAvailability::assertKind(ConnHeldSessions::Kind);
        $gateway = $this->nodes->activeGatewayId() ?? throw new ResourceOperationException('conn.gateway_missing', 'A held session needs one active Gateway Node.', 409);

        return DB::transaction(function () use ($environmentId, $node, $renewsId, $provenance, $gateway): ConnPairing|Operation|null {
            $environment = ConnEnvironment::query()->lockForUpdate()->find($environmentId);
            if (! $environment instanceof ConnEnvironment) {
                return null;
            }
            if ($renewsId !== null) {
                $renews = ConnPairing::query()->lockForUpdate()->whereKey($renewsId)->where('conn_environment_id', $environment->id)->where('held', true)
                    ->whereNotNull('session')->whereNull('withdrawn_at')->whereNull('revoked_at')
                    ->where(static fn ($due) => $provenance
                        ? $due->where('orbit_held', false)->where('session_expires_at', '>', CarbonImmutable::now())
                        : $due->where('session_expires_at', '<', CarbonImmutable::now()->addDays(ConnRenewalSweep::MarginDays)))->first();
                if ($provenance && $renews instanceof ConnPairing && Operation::query()->where('kind', ConnHeldSessions::Kind)
                    ->where('target_type', 'conn_pairing')->where('target_id', $renews->id)->where('input->provenance_upgrade', true)->exists()) {
                    Log::warning('conn.held_provenance_missing', ['environment_id' => $environment->environment_id, 'pairing_id' => $renews->id]);

                    return null;
                }
                $node = $renews instanceof ConnPairing ? Node::query()->find($renews->node_id) : null;
                // A Node that lost its access gets no new session; the sweep withdraws its old one.
                if (! $node instanceof Node || ! $this->access->allows($node, $environment)) {
                    return null;
                }
            }
            if (! $node instanceof Node) {
                return null;
            }
            $open = Operation::query()->where('kind', ConnHeldSessions::Kind)->where('input->conn_environment_id', $environment->id)
                ->where('input->caller_node_id', $node->id)->whereNotIn('status', OperationStatus::terminalValues())->first();
            if ($open instanceof Operation) {
                if ($provenance) {
                    return null;
                }
                if ($renewsId !== null && $open->status === OperationStatus::Queued && $open->attempts === 0
                    && $open->cancel_requested_at === null && ($open->input['renews_pairing_id'] ?? null) === $renewsId) {
                    if (RustConnOperations::owns($open)) {
                        app(RustConnOperations::class)->enqueue($open);
                    } else {
                        app(SwampDispatch::class)->retry($open);
                    }
                }

                return $open;
            }
            if ($renewsId === null && ($current = $this->held->current($node, $environment)) instanceof ConnPairing) {
                return $current;
            }
            $this->assertServer($environment);
            $pairing = ConnPairing::query()->create(['node_id' => $node->id, 'conn_environment_id' => $environment->id, 'held' => true,
                'client_label' => $node->name.' via Orbit '.Str::lower(Str::random(8))]);
            $rust = app(RustConnOperations::class);
            $socket = $rust->socket();
            $reference = ['vault' => 'orbit-control-inputs', 'key' => 'conn-session-hold-'.Str::uuid()];

            $operation = $this->operations->execute(ConnHeldSessions::Kind, 'conn_pairing', $pairing->id, $gateway, [
                'conn_environment_id' => $environment->id, 'caller_node_id' => $node->id, 'pairing_ids' => [$pairing->id],
                'renews_pairing_id' => $renewsId, ...$provenance ? ['provenance_upgrade' => true] : [],
                'intent' => ['url' => $environment->url, 'environment' => $environment->id, 'pairing_id' => $pairing->id, 'label' => $pairing->client_label,
                    // orbitHeld: a Conn Server from 0.7.1 records the session as Orbit-held, which its opt-out and sender attribution
                    // trust; an older one ignores the field.
                    'request_body' => json_encode(['label' => $pairing->client_label, 'scopes' => IssueConnPairingAction::Scopes,
                        'sessionTtl' => ConnSessionLifetime::UntilRevoked, 'orbitHeld' => true], JSON_THROW_ON_ERROR)],
                'execution_secrets' => ['admin_session' => $reference],
            ], $renewsId !== null ? 'schedule' : 'operator', null, start: $socket === null);
            if ($socket !== null && $operation->wasRecentlyCreated) {
                $rust->bind($operation, $socket, $environment->admin_session);
            }

            return $operation;
        });
    }

    /** A host server takes a hold while the Gateway's admin session lasts; a container's server also needs its Instance up and kept. */
    private function assertServer(ConnEnvironment $environment): void
    {
        $instance = $environment->instance;
        // A clone's server is usable from its create's end, before its completion makes the Instance active.
        if ($instance?->status === InstanceState::Removing) {
            throw new ResourceOperationException('instance.removal_conflict', 'The Instance is being removed.', 409);
        }
        if ($instance?->runtime?->power_state === InstanceRuntimePowerState::Stopped) {
            throw new ResourceOperationException('conn.environment_asleep', "{$environment->label} is asleep. Wake its Instance, then read again.", 409);
        }
        if (! $environment->admin_session_expires_at->isFuture()) {
            throw new ResourceOperationException('conn.session_expired', "The Gateway's admin session on {$environment->label} expired. Renew it first.", 409);
        }
    }
}
