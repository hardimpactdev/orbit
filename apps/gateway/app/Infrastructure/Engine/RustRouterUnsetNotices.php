<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use Illuminate\Support\Facades\DB;
use Throwable;

final readonly class RustRouterUnsetNotices
{
    public function __construct(private RustFirewallNotices $notices) {}

    /**
     * Releases each committed router-unset pair to the durable relay, which skips notices a pair still holds, and runs that relay:
     * it deletes each notice only after the serving Reverb took it, in id order, so the pair keeps its order and a failed broadcast
     * is sent again instead of lost.
     */
    public function relay(?int $operationId = null): void
    {
        $operations = DB::table('rust_cluster_router_unset_notices')
            ->when($operationId !== null, static fn ($query) => $query->where('operation_id', $operationId))
            ->orderBy('operation_id')->limit(16)->pluck('operation_id');
        $released = false;
        foreach ($operations as $id) {
            try {
                $released = DB::table('rust_cluster_router_unset_notices')->where('operation_id', $id)->delete() !== 0 || $released;
            } catch (Throwable $exception) {
                // One pair that cannot be released stays for the next tick; it must not stop the others or the engine tick.
                report($exception);
            }
        }
        if ($released) {
            $this->notices->relay();
        }
    }
}
