<?php

declare(strict_types=1);

namespace App\Domain\Operations;

use App\Models\Node;
use App\Models\Operation;

/**
 * The Node that requested an Operation may follow it, and cancel it unless a removal or a reservation's finalize, with node access to
 * any Node: Conn callers follow their own effects without access to the Operation's serving Node
 * (docs/reference/conn.md#cancel-a-create-or-a-completion). It adds to the core rule of `ServingNode::OperationOwning`
 * for `operation:show` and `operation:cancel`, which stays the way for every other caller.
 */
final readonly class OperationRequester
{
    /** Kinds a requester may follow, with the target type each records. */
    private const array TARGETS = [
        'conn.pairing_create' => 'conn_pairing', 'conn.pairing_revoke' => 'conn_pairing_node', 'conn.gateway_sessions_revoke' => 'conn_environment',
        'conn.environment_renew' => 'conn_environment', 'conn.session_hold' => 'conn_pairing',
        'instance.create' => 'instance', 'instance.finalize' => 'instance', 'instance.complete' => 'instance', 'instance.destroy' => 'instance',
    ];

    /** A removal and a reservation's finalize end retained: a requester follows them and never cancels them. */
    private const array NOT_CANCELLED = ['instance.destroy', 'instance.finalize'];

    public static function follows(Node $caller, Operation $operation): bool
    {
        $target = self::TARGETS[$operation->kind] ?? null;
        if ($target === null || $operation->target_type !== $target) {
            return false;
        }

        // Instance lifecycle admission records its caller as node:<id>. A clone's completion is read by the Node that started it (Conn's
        // Retry) and by the Node that created the clone, whose create admitted the first completion: the create's reader follows it.
        $node = 'node:'.$caller->id;

        return match ($operation->kind) {
            'instance.create', 'instance.finalize' => $operation->triggered_by === $node,
            'instance.destroy' => $operation->triggered_by === $node && ($operation->state['conn_destroy_caller_node_id'] ?? null) === $caller->id,
            'instance.complete' => $operation->triggered_by === $node || Operation::query()->where('kind', 'instance.create')
                ->where('target_type', 'instance')->where('target_id', $operation->target_id)->where('triggered_by', $node)->exists(),
            default => $operation->callerNodeId() === $caller->id,
        };
    }

    public static function cancels(Node $caller, Operation $operation): bool
    {
        return ! in_array($operation->kind, self::NOT_CANCELLED, true) && self::follows($caller, $operation);
    }
}
