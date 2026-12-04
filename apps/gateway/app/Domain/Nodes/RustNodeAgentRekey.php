<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Operations\OperationStore;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;
use SensitiveParameter;

final readonly class RustNodeAgentRekey
{
    public const string Kind = 'node.agent_rekey';

    public const string Transfers = 'node_agent_rekey_transfers';

    private const string Path = '/etc/orbit/agent/secret';

    private const string RecipientPath = '/etc/orbit/executor/agent-rekey.key';

    private const string Unit = 'orbit-agent.service';

    public function __construct(private RustReceiptPlan $worker, private StartOperationAction $operations, private ManagedNodeEligibility $eligibility) {}

    /** A recipient is provisioned out of band after independent recovery has been qualified for that Node. */
    public function admit(Node $node): ?Operation
    {
        $configured = config('orbit.node_agent_rekey_recipients.'.$node->id);
        $recipient = is_string($configured) ? base64_decode($configured, true) : false;
        if ($recipient === false || strlen($recipient) !== SODIUM_CRYPTO_BOX_PUBLICKEYBYTES
            || ! $this->worker->available(self::Kind, $node->id, [
                'file.sealed.ensure', 'systemd.unit.restart', 'systemd.unit.read', 'file.private.match',
            ], [])) {
            return null;
        }

        return DB::transaction(function () use ($node, $recipient): ?Operation {
            $locked = Node::query()->lockForUpdate()->findOrFail($node->id);
            $previous = $locked->agent_secret_hash;
            if (! $this->eligibility->allows($locked) || ! is_string($previous) || preg_match('/\A[0-9a-f]{64}\z/', $previous) !== 1) {
                return null;
            }

            return $this->bind($locked, $recipient, $previous, bin2hex(random_bytes(32)));
        });
    }

    private function bind(Node $node, string $recipient, string $previous, #[SensitiveParameter] string $secret): Operation
    {
        $verifier = hash('sha256', $secret);
        $sealed = base64_encode(sodium_crypto_box_seal($secret, $recipient));
        $operation = $this->operations->execute(self::Kind, 'node', $node->id, $node->id,
            ['_agent_rekey' => ['node_id' => $node->id, 'verifier_hash' => $verifier]], 'operator-recovery', null,
            lockKey: OperationStore::lockKey('node', $node->id), start: false);
        if (! $operation->wasRecentlyCreated) {
            return $operation;
        }

        DB::table(self::Transfers)->insert(['operation_id' => $operation->id, 'sealed' => $sealed]);
        $file = ['path' => self::Path, 'sha256' => $verifier];
        $unit = ['unit' => self::Unit, 'budget_ms' => 30_000];
        $this->worker->bind($operation, [
            'write-agent-key' => ['action' => 'file.sealed.ensure', 'input' => [
                ...$file, 'recipient_path' => self::RecipientPath, 'from_sha256' => $previous,
                'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0600'],
            ]],
            'restart-agent' => ['action' => 'systemd.unit.restart', 'input' => $unit, 'receipt_expect' => ['state' => 'restarted']],
            'verify-agent' => ['action' => 'systemd.unit.read', 'input' => $unit, 'expect' => ['active_state' => 'active']],
            'verify-key' => ['action' => 'file.private.match', 'input' => $file, 'expect' => ['matches' => true]],
        ]);

        return $operation;
    }
}
