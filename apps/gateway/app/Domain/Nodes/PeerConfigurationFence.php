<?php

declare(strict_types=1);

namespace App\Domain\Nodes;

use App\Actions\Operations\ExpireOperationAction;
use App\Domain\Operations\OperationIdempotency;
use App\Domain\Operations\OperationStatus;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Support\ValidatedData;
use Closure;
use Illuminate\Support\Facades\DB;

/** Serializes admission of writers of a Node's WireGuard peer configuration. */
final readonly class PeerConfigurationFence
{
    public const array Kinds = ['fleet.peer_dns', 'node.converge', 'node.remove'];

    /**
     * @template T
     *
     * @param  list<int>  $nodes
     * @param  Closure(): T  $write
     * @return ($kind is null ? T : T|Operation)
     */
    public function hold(array $nodes, Closure $write, ?string $kind = null): mixed
    {
        // The SQLite connection uses IMMEDIATE transactions. Keep the conflict check and the write in the same transaction.
        return DB::transaction(function () use ($nodes, $write, $kind): mixed {
            if ($kind !== null && ($existing = app(OperationIdempotency::class)->replay($kind)) !== null) {
                return $existing;
            }
            if ($nodes === []) {
                return $write();
            }
            $operations = Operation::query()->whereIn('kind', self::Kinds)
                ->where(static fn ($query) => $query->whereNotIn('status', OperationStatus::terminalValues())
                    ->orWhere(static fn ($timeout) => $timeout->whereNotNull('state->native_timeout')->whereNotNull('lock_key')))
                ->get();

            foreach ($operations as $operation) {
                if (! $operation->status->terminal() || ExpireOperationAction::awaitsSettlement($operation)) {
                    $held = ValidatedData::integerList($operation->input['peer_configuration_nodes'] ?? self::previousScope($operation));
                    if (array_intersect($nodes, $held) !== []) {
                        throw new ResourceOperationException('vpn.peer_dns_busy', 'Another Operation owns the WireGuard peer configuration.', 409);
                    }
                }
            }

            return $write();
        });
    }

    /** @return list<int> */
    private static function previousScope(Operation $operation): array
    {
        $node = $operation->node_id;
        $target = $node === null ? [] : [$node];

        return match ($operation->kind) {
            'node.remove' => ValidatedData::integerList($operation->input['participant_node_ids'] ?? $target),
            'node.converge' => data_get($operation->input, '_converge.network.base') === true ? [] : $target,
            default => $target,
        };
    }
}
