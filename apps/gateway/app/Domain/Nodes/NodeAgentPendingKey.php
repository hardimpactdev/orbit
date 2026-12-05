<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Models\Node;
use Illuminate\Support\Facades\DB;

/**
 * The pending agent key of a rekey (docs/reference/node-agent.md#agent-secret). While it is pending the Gateway accepts the
 * current and the pending key, so the agent stays trusted whichever key is on the Node. It settles in one of three ways:
 * the agent logs in with it, the rekey's end check proves it on the Node, or another writer records a new current key.
 */
final class NodeAgentPendingKey
{
    public const string Transfers = 'node_agent_rekey_transfers';

    /**
     * The agent proved it holds the pending key: only that key is accepted from now on. The swap compares the stored
     * ciphertext, so a pending key that changed or settled meanwhile is left alone.
     */
    public static function promoteOnLogin(Node $node): void
    {
        $pending = $node->getRawOriginal('agent_secret_pending_hash');
        if (! is_string($pending)) {
            return;
        }
        DB::transaction(static function () use ($node, $pending): void {
            $swapped = DB::table('nodes')->where('id', $node->id)->where('agent_secret_pending_hash', $pending)
                ->update(['agent_secret_hash' => $pending, 'agent_secret_pending_hash' => null]);
            if ($swapped === 1) {
                DB::table(self::Transfers)->where('node_id', $node->id)->delete();
            }
        });
    }

    /**
     * The rekey's end check proved this verifier on the Node. Promotes it only while it is still the pending key; a key the
     * agent already promoted, or one another writer replaced, stays as it is. Call inside a transaction.
     */
    public static function promoteVerified(int $nodeId, string $verifier): void
    {
        $node = Node::query()->lockForUpdate()->findOrFail($nodeId);
        $pending = $node->agent_secret_pending_hash;
        if (is_string($pending) && hash_equals($pending, $verifier)) {
            $node->forceFill(['agent_secret_hash' => $verifier, 'agent_secret_pending_hash' => null])->save();
            DB::table(self::Transfers)->where('node_id', $nodeId)->delete();
        }
    }

    /**
     * The attributes every other writer of agent_secret_hash saves with it: the recorded key supersedes any pending key.
     * Call forget() for the Node after saving them.
     *
     * @return array{agent_secret_hash: string, agent_secret_pending_hash: null}
     */
    public static function recorded(string $hash): array
    {
        return ['agent_secret_hash' => $hash, 'agent_secret_pending_hash' => null];
    }

    /** Deletes the Node's sealed transfer once its pending key is gone. */
    public static function forget(int $nodeId): void
    {
        DB::table(self::Transfers)->where('node_id', $nodeId)->delete();
    }
}
