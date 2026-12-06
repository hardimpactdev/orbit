<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Actions\Operations\StartOperationAction;
use App\Domain\Operations\OperationStore;
use App\Domain\Shared\ResourceOperationException;
use App\Infrastructure\Engine\RustReceiptPlan;
use App\Models\Node;
use App\Models\Operation;
use Illuminate\Support\Facades\DB;
use SensitiveParameter;

/**
 * Admits node.agent_rekey to the Rust engine (docs/reference/node-agent.md#agent-secret). The new key is sealed to the
 * Node's executor database recipient, which the Node's converge makes and enrolls; only its verifier is recorded.
 */
final readonly class RustNodeAgentRekey
{
    public const string Kind = 'node.agent_rekey';

    public const string Transfers = NodeAgentPendingKey::Transfers;

    public const string RecipientFeature = 'file.sealed.ensure_recipient_base64';

    private const string Path = '/etc/orbit/agent/secret';

    private const string RecipientPath = '/etc/orbit/executor/database.key';

    private const string Unit = 'orbit-agent.service';

    /** @var list<string> */
    private const array Actions = ['file.sealed.ensure', 'systemd.unit.restart', 'systemd.unit.read', 'file.private.match'];

    private const string StabilityFeature = 'systemd.unit.read_stability';

    /** How long the agent must run without a systemd restart after the rekey restart. */
    private const int StabilityMs = 10_000;

    public function __construct(private RustReceiptPlan $worker, private StartOperationAction $operations, private ManagedNodeEligibility $eligibility) {}

    /**
     * Records the Operation and its pending key, or refuses with nothing recorded. A pending key that is still unsettled is
     * sent again instead of a new one: it may already be on the Node.
     *
     * @throws ResourceOperationException node.executor_unavailable, node.agent_rekey_ineligible, node.agent_rekey_transfer_unavailable
     */
    public function admit(Node $node): Operation
    {
        $recipient = is_string($node->executor_database_recipient) ? base64_decode($node->executor_database_recipient, true) : false;
        if ($recipient === false || strlen($recipient) !== SODIUM_CRYPTO_BOX_PUBLICKEYBYTES
            || ! $this->worker->available(self::Kind, $node->id, self::Actions, [self::RecipientFeature, self::StabilityFeature], owned: true)) {
            throw new ResourceOperationException('node.executor_unavailable', 'The Node executor cannot rekey the agent. Run orbit node:converge <node> --base to enroll its recipient and actions.', 409);
        }

        return DB::transaction(function () use ($node, $recipient): Operation {
            $locked = Node::query()->lockForUpdate()->findOrFail($node->id);
            $current = $locked->agent_secret_hash;
            if (! $this->eligibility->allows($locked) || ! is_string($current) || preg_match('/\A[0-9a-f]{64}\z/D', $current) !== 1) {
                throw new ResourceOperationException('node.agent_rekey_ineligible', 'A rekey requires an active, managed Linux Node with a recorded agent verifier.', 409);
            }
            $pending = $locked->agent_secret_pending_hash;
            if (is_string($pending)) {
                $transfer = DB::table(self::Transfers)->where('node_id', $locked->id)->where('verifier_hash', $pending)->exists();
                if (! $transfer) {
                    throw new ResourceOperationException('node.agent_rekey_transfer_unavailable', 'The pending agent key has no sealed transfer. Run orbit node:converge <node> to settle the agent key.', 409);
                }

                return $this->bind($locked, $current, $pending);
            }

            return $this->stage($locked, $recipient, $current, bin2hex(random_bytes(32)));
        });
    }

    private function stage(Node $node, string $recipient, string $current, #[SensitiveParameter] string $secret): Operation
    {
        $verifier = hash('sha256', $secret);
        $sealed = base64_encode(sodium_crypto_box_seal($secret, $recipient));
        $operation = $this->bind($node, $current, $verifier);
        if ($operation->wasRecentlyCreated) {
            $node->forceFill(['agent_secret_pending_hash' => $verifier])->save();
            DB::table(self::Transfers)->insert(['node_id' => $node->id, 'verifier_hash' => $verifier, 'sealed' => $sealed]);
        }

        return $operation;
    }

    private function bind(Node $node, string $current, string $verifier): Operation
    {
        $operation = $this->operations->execute(self::Kind, 'node', $node->id, $node->id,
            ['_agent_rekey' => ['node_id' => $node->id, 'verifier_hash' => $verifier]], 'operator-recovery', null,
            lockKey: OperationStore::lockKey('node', $node->id), start: false);
        if (! $operation->wasRecentlyCreated) {
            return $operation;
        }

        $file = ['path' => self::Path, 'sha256' => $verifier];
        $unit = ['unit' => self::Unit, 'budget_ms' => 30_000];
        // A crash-looping agent reads `active` right after the restart. The second read waits and must see the same
        // restart count, so a unit systemd keeps restarting fails the check.
        $stability = ['action' => 'systemd.unit.read', 'input' => [...$unit, 'stability' => true], 'expect' => ['active_state' => 'active']];
        $this->worker->bind($operation, [
            'write-agent-key' => ['action' => 'file.sealed.ensure', 'input' => [
                ...$file, 'recipient_path' => self::RecipientPath, 'from_sha256' => $current,
                'owner' => ['user' => 'root', 'group' => 'root', 'mode' => '0600'],
            ]],
            'restart-agent' => ['action' => 'systemd.unit.restart', 'input' => $unit, 'receipt_expect' => ['state' => 'restarted']],
            'verify-agent' => [...$stability, 'capture' => true],
            'verify-agent-stable' => [...$stability, 'delay_after' => 'verify-agent', 'delay_ms' => self::StabilityMs,
                'expect_from' => ['step' => 'verify-agent', 'field' => 'n_restarts']],
            'verify-key' => ['action' => 'file.private.match', 'input' => $file, 'expect' => ['matches' => true]],
        ]);

        return $operation;
    }
}
