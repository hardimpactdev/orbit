<?php

declare(strict_types=1);

namespace App\Actions\Fleet;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Fleet\RustPeerDnsAdmission;
use App\Domain\Nodes\NodeNetworkConvergeInput;
use App\Domain\Nodes\PeerConfigurationFence;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Swamp\SwampSshExecutionInput;
use App\Infrastructure\WireGuard\PeerDnsPolicy;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;

/** Binds one managed peer’s policy and chooses the supported writer at admission. */
final readonly class AdmitPeerDnsAction
{
    public function __construct(private PeerDnsPolicy $policy, private StartOperationAction $start) {}

    public function execute(Node $node, ?string $triggeredBy = null, ?string $requestId = null): Operation
    {
        if (($existing = app(OperationIdempotency::class)->replay('fleet.peer_dns')) !== null) {
            return $existing;
        }

        return app(PeerConfigurationFence::class)->hold([$node->id], function () use ($node, $triggeredBy, $requestId): Operation {
            $node->refresh()->load('roles');
            if (! $this->policy->manages($node)) {
                throw new ResourceOperationException('vpn.peer_dns_unmanaged', 'The Node does not use the managed peer DNS policy.', 422);
            }
            $server = $this->policy->server($node);
            $domains = $this->policy->domains($node);

            $input = [
                'peer_configuration_nodes' => [$node->id],
                'intent' => ['ssh' => app(SwampSshExecutionInput::class)->forNode($node),
                    'server' => $server, 'dns_server' => $server, 'public_key' => $node->wireguard_public_key,
                    'domains' => $domains,
                    'dns_hook' => NodeNetworkConvergeInput::dnsHook($server, $domains), 'probe' => PeerDnsPolicy::PRIVATE_PROBE],
            ];
            $rust = app(RustPeerDnsAdmission::class);
            $plan = $rust->plan($node->id, $input['intent']);

            return DB::transaction(function () use ($node, $input, $triggeredBy, $requestId, $rust, $plan): Operation {
                $operation = $this->start->execute('fleet.peer_dns', 'peer_dns', $node->id, $node->id, $input,
                    $triggeredBy, $requestId, lockKey: OperationStore::lockKey('peer_dns', $node->id), start: $plan === null);
                if ($plan !== null) {
                    $rust->bind($operation, $plan);
                }

                return $operation;
            });
        }, kind: 'fleet.peer_dns');
    }
}
