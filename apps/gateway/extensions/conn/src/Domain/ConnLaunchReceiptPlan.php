<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Domain\Executor\ExecutorOrderSigner;
use App\Domain\Instances\ContainerServer;
use App\Domain\Instances\InstanceFolderPlan;
use App\Domain\Instances\InstanceHostIntent;
use App\Domain\Operations\OperationKinds;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Infrastructure\MachineSoftware\CurrentRecipe;
use App\Models\InstanceRuntime;
use App\Models\Node;
use App\Models\Operation;
use App\Support\ValidatedData;
use Orbit\Extensions\Conn\Data\ConnLaunchRequestData;
use Orbit\Extensions\Conn\Models\ConnLaunchIntent;
use SodiumException;
use stdClass;

final readonly class ConnLaunchReceiptPlan
{
    public const string Inspect = 'conn.guest_project.inspect';

    public const string Send = 'conn.guest_thread.send';

    public const string Read = 'conn.guest_thread.read';

    public const string Step = 'handoff';

    // Leave room for signing metadata, the guest identity and base64 expansion within MAX_ORDER_BYTES.
    private const int MaxInputBytes = 2500;

    public function __construct(private RustReceiptPlan $plans, private CurrentRecipe $recipe) {}

    public function candidateFor(int $nodeId): bool
    {
        $recipient = $this->recipient($nodeId);

        return $recipient !== null
            && $this->plans->available(OperationKinds::ConnLaunchInspect, $nodeId, [self::Inspect], [])
            && $this->plans->available(OperationKinds::ConnLaunchDispatch, $nodeId, [self::Send, self::Read], ['conn.guest_thread.recipient.'.hash('sha256', $recipient)]);
    }

    public static function supportsRequest(ConnLaunchRequestData $request): bool
    {
        return strlen($request->privateRequest()) <= 1024;
    }

    /** @return array{at:array{instance:array{project:string,name:string}}, server:array<string,mixed>}|null */
    public function target(Operation $launch, InstanceRuntime $runtime, ?string $environmentId): ?array
    {
        if (ConnLaunchRustSettlement::socketOf($launch) === null || $runtime->container_server !== ContainerServer::Conn) {
            return null;
        }
        $node = Node::query()->findOrFail($runtime->node_id);
        $folders = $this->recipe->currentRecipe()->instances;
        if ($folders === null) {
            return null;
        }
        $agent = InstanceFolderPlan::for($folders, InstanceFolderPlan::shift($node))['agent'];
        if ($agent['version'] !== $runtime->agent_version) {
            return null;
        }
        if ($environmentId === null) {
            return null;
        }

        foreach ($folders->agent as $part => $pin) {
            if (! $pin->nodeOnly && isset($pin->bin['conn-server'])) {
                return [
                    'at' => ['instance' => ['project' => $runtime->incus_project, 'name' => $runtime->container_name]],
                    'server' => ['binary' => $agent['path'].'/'.$agent['version'].'/agent/'.$part.'/'.$pin->bin['conn-server'],
                        'home' => '/home/agent/.t3', 'uid' => InstanceHostIntent::AgentUid, 'gid' => InstanceHostIntent::AgentUid,
                        'environment_id' => $environmentId, 'witness_folder' => 'orbit-launch-witnesses'],
                ];
            }
        }

        return null;
    }

    /** @param array<string, mixed> $target */
    public function inspect(Operation $operation, array $target): void
    {
        $server = ValidatedData::object($target['server'] ?? null);
        $environmentId = ValidatedData::string($server['environment_id'] ?? null);
        $this->plans->bind($operation, [self::Step => [
            'action' => self::Inspect,
            'input' => [...$target, 'workspace' => '/srv/workspace', 'seal_to' => ExecutorOrderSigner::fromConfig()->sealRecipient()],
            'receipt_expect' => ['environment_id' => $environmentId],
        ]]);
    }

    /** @param array<string, mixed> $target
     * @return array{action: string, input:array<string,mixed>, receipt_expect:array<string,mixed>}|null
     */
    public function dispatch(Operation $parent, int $childId, array $target, bool $recover): ?array
    {
        $encoded = ConnLaunchIntent::query()->findOrFail($parent->id)->dispatch;
        $frozen = $encoded === null ? null : json_decode($encoded, flags: JSON_THROW_ON_ERROR);
        $nodeId = $parent->node_id;
        $recipient = $nodeId === null ? null : $this->recipient($nodeId);
        if (! $frozen instanceof stdClass || $recipient === null) {
            return null;
        }
        $action = $recover ? self::Read : self::Send;
        $binding = ['action' => $action, 'operation' => $childId.':'.self::Step, 'target' => (string) $parent->node_id, 'incarnation' => $frozen->incarnation];
        $request = $frozen->request;
        $payload = $recover ? ['thread_id' => $request->threadId, 'project_id' => $request->projectId,
            'message_id' => $request->initialMessage->messageId, 'message_sha256' => hash('sha256', $request->initialMessage->text)] : $request;
        $bytes = json_encode(['binding' => $binding, 'secret' => $payload], ConnLaunchRequestData::EncodingFlags);
        $input = [...$target, 'incarnation' => $frozen->incarnation, 'sealed' => base64_encode(sodium_crypto_box_seal($bytes, $recipient))];
        if (strlen(json_encode($input, JSON_THROW_ON_ERROR)) > self::MaxInputBytes) {
            return null;
        }

        return ['action' => $action, 'input' => $input, 'receipt_expect' => ['incarnation' => $frozen->incarnation]];
    }

    /** @param array{action: string, input:array<string,mixed>, receipt_expect:array<string,mixed>} $step */
    public function bindDispatch(Operation $operation, array $step): void
    {
        $this->plans->bind($operation, [self::Step => $step]);
    }

    private function recipient(int $nodeId): ?string
    {
        $encoded = config('conn_launch.recipients.'.$nodeId);
        $key = is_string($encoded) ? base64_decode($encoded, true) : false;
        if ($key === false || strlen($key) !== SODIUM_CRYPTO_BOX_PUBLICKEYBYTES) {
            return null;
        }
        try {
            sodium_crypto_scalarmult(str_repeat("\xF0", SODIUM_CRYPTO_BOX_SECRETKEYBYTES), $key);
        } catch (SodiumException) {
            return null;
        }

        return $key;
    }
}
