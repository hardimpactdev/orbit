<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use Illuminate\Support\Facades\DB;

final readonly class RustRouterUnsetNotices
{
    public function __construct(private RustFirewallNotices $notices) {}

    /** Claim each pair together so concurrent request and idle relays keep its delivery order. */
    public function relay(?int $operationId = null): void
    {
        $operations = DB::table('rust_cluster_router_unset_notices')
            ->when($operationId !== null, static fn ($query) => $query->where('operation_id', $operationId))
            ->orderBy('operation_id')->limit(16)->pluck('operation_id');
        foreach ($operations as $id) {
            $rows = DB::transaction(static function () use ($id): array {
                $batches = DB::table('rust_cluster_router_unset_notices')->where('operation_id', $id);
                $batch = $batches->first();
                if ($batch === null) {
                    return [];
                }
                $outbox = DB::table('rust_firewall_notices')->whereIn('id', [$batch->created_notice_id, $batch->updated_notice_id]);
                $rows = (clone $outbox)->orderBy('id')->get()->all();
                $outbox->delete();
                $batches->delete();

                return $rows;
            }, attempts: 3);
            foreach ($rows as $row) {
                $this->notices->deliver((string) $row->type, (string) $row->notice, (string) $row->created_at, (bool) $row->fleet);
            }
        }
    }
}
