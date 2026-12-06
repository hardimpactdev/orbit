<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use Illuminate\Support\Facades\DB;
use Throwable;

final readonly class RustRouterUnsetNotices
{
    /**
     * Releases each committed router-unset pair to the durable relay, which skips notices a pair still holds. The engine subscriber's
     * own relay sends the pair on its next tick, in id order, deleting each notice only after both the machine bus and the serving
     * Reverb took it.
     */
    public function relay(?int $operationId = null): void
    {
        $operations = DB::table('rust_cluster_router_unset_notices')
            ->when($operationId !== null, static fn ($query) => $query->where('operation_id', $operationId))
            ->orderBy('operation_id')->limit(16)->pluck('operation_id');
        foreach ($operations as $id) {
            try {
                DB::table('rust_cluster_router_unset_notices')->where('operation_id', $id)->delete();
            } catch (Throwable $exception) {
                // One pair that cannot be released stays for the next tick; it must not stop the others or the engine tick.
                report($exception);
            }
        }
    }
}
