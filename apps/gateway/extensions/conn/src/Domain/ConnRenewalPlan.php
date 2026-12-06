<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Instances\ContainerServer;
use App\Domain\Instances\InstanceFolderPlan;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Operations\OperationVersions;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use Orbit\Extensions\Conn\Actions\AdmitConnRenewalAction;
use Orbit\Extensions\Conn\Actions\IssueConnPairingAction;
use Orbit\Extensions\Conn\Actions\RegisterConnEnvironmentAction;
use Orbit\Extensions\Conn\Models\ConnEnvironment;

final readonly class ConnRenewalPlan
{
    public const string Step = 'issue-session';

    public const string Action = 'conn.guest_session.issue';

    public function __construct(private RustReceiptPlan $plans, private CurrentRecipe $recipe) {}

    /**
     * The one step of a renewal, on the executor of the Instance's Node. A renewal has no other path: a Node that does not report
     * the action refuses with 409 `conn.executor_unavailable` before anything is recorded.
     *
     * @return array{action: string, input: array{binary: string, ...}, receipt_expect: array<string, mixed>}
     */
    public function step(InstanceRuntime $runtime, Node $node, ConnEnvironment $environment): array
    {
        $kind = AdmitConnRenewalAction::Kind;
        if (OperationVersions::admit($kind) !== 1 || ! $this->plans->available($kind, $node->id, [self::Action], [], owned: true)) {
            throw new ResourceOperationException('conn.executor_unavailable', "The Instance's Node cannot run the session renewal on its executor.", 409);
        }
        $folders = $this->recipe->currentRecipe()->instances;
        $server = $runtime->server();
        $binary = null;
        if ($folders !== null) {
            $agent = InstanceFolderPlan::for($folders, InstanceFolderPlan::shift($node))['agent'];
            if ($agent['version'] === $runtime->agent_version) {
                foreach ($folders->agent as $part => $pin) {
                    if (! $pin->nodeOnly && isset($pin->bin[$server->bin()])) {
                        $binary = $agent['path'].'/'.$agent['version'].'/agent/'.$part.'/'.$pin->bin[$server->bin()];
                        break;
                    }
                }
            }
        }
        if ($binary === null) {
            throw new ResourceOperationException('conn.renewal_unavailable', 'The recorded Instance server program is outside the current machine recipe.', 503);
        }

        return [
            'action' => self::Action,
            'input' => [
                'at' => ['instance' => ['project' => $runtime->incus_project, 'name' => $runtime->container_name]],
                'binary' => $binary,
                'home' => '/home/agent/.t3',
                'uid' => InstanceHostIntent::AgentUid,
                'gid' => InstanceHostIntent::AgentUid,
                'environment_id' => $environment->environment_id,
                'session' => [
                    'label' => RegisterConnEnvironmentAction::GATEWAY_CLIENT_LABEL,
                    // A later admission on this same revision must not issue again after an uncertain result.
                    'subject' => 'orbit-renew:'.$environment->id.':'.$environment->cleanup_version,
                    'scopes' => IssueConnPairingAction::Scopes,
                    'ttl' => $server === ContainerServer::Conn ? '3650d' : '30d',
                    'seal_to' => ExecutorOrderSigner::fromConfig()->sealRecipient(),
                ],
            ],
            'receipt_expect' => ['scopes' => IssueConnPairingAction::Scopes],
        ];
    }

    /** @param array<string,mixed> $step */
    public function bind(Operation $operation, array $step): void
    {
        $this->plans->bind($operation, [self::Step => $step]);
    }
}
