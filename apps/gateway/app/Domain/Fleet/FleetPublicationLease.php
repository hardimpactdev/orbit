<?php

declare(strict_types=1);

namespace App\Domain\Fleet;

use App\Domain\Operations\NativeRunCancellation;
use App\Domain\Shared\ResourceOperationException;
use App\Models\Operation;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\DB;

final readonly class FleetPublicationLease
{
    public static function tracks(string $kind): bool
    {
        return in_array($kind, ['fleet.rollout', 'fleet.cli_converge', 'node.converge'], true);
    }

    /** Called inside admission before any native work is dispatched. */
    public function admit(Operation $operation): void
    {
        if (! self::tracks($operation->kind)) {
            return;
        }

        $intent = array_map(ValidatedData::object(...), (array) ($operation->input['nodes'] ?? []));
        if ($operation->kind === 'fleet.cli_converge') {
            $intent = array_filter($intent, static fn (array $node): bool => ($node['release'] ?? null) !== null
                && ($node['skip_reason'] ?? null) === null && ($node['plan_error'] ?? null) === null);
        }
        $nodes = $operation->kind === 'node.converge' ? [$operation->target_id] : array_map(ValidatedData::integer(...), array_column($intent, 'node_id'));
        sort($nodes, SORT_NUMERIC);
        foreach (array_unique($nodes) as $node) {
            if (DB::table('fleet_publication_leases')->insertOrIgnore(['node_id' => $node, 'operation_id' => $operation->id]) !== 1) {
                throw new ResourceOperationException('operation.target_busy', 'A Node publication is already running.', 409);
            }
        }
    }

    /** Keep native leases while the run may still be writing after a timeout. */
    public function settle(Operation $operation): void
    {
        if (self::tracks($operation->kind) && $operation->status->terminal()
            && (isset(ValidatedData::object($operation->state['engine'] ?? [])['receipt_outcome']) || app(NativeRunCancellation::class)->settled($operation))) {
            DB::table('fleet_publication_leases')->where('operation_id', $operation->id)->delete();
        }
    }
}
