<?php

declare(strict_types=1);

namespace App\Infrastructure\Engine;

use App\Jobs\Operations\StartAdmittedSwampRun;
use App\Support\ValidatedData;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;

final readonly class RustFirewallStarts
{
    /** The queued job locks its Operation before starting it. A lost enqueue confirmation can safely retry the same ID. */
    public function dispatch(): void
    {
        foreach (DB::table('rust_firewall_starts')->orderBy('operation_id')->limit(16)->pluck('operation_id') as $id) {
            Bus::dispatch(new StartAdmittedSwampRun(ValidatedData::integer($id)));
            DB::table('rust_firewall_starts')->where('operation_id', $id)->delete();
        }
    }
}
