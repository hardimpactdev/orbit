<?php

declare(strict_types=1);

namespace Orbit\Extensions\Conn\Domain;

use App\Support\ValidatedData;
use Illuminate\Support\Facades\Bus;
use Illuminate\Support\Facades\DB;
use Orbit\Extensions\Conn\Jobs\RunRustConnOperation;

/** Starts committed public admissions. Provider attempts already fence duplicate delivery. */
final class ConnProviderStarts
{
    public function dispatch(): void
    {
        $starts = DB::table('conn_provider_starts');
        foreach ((clone $starts)->orderBy('operation_id')->limit(16)->pluck('operation_id') as $id) {
            Bus::dispatch(new RunRustConnOperation(ValidatedData::integer($id)));
            (clone $starts)->where('operation_id', $id)->delete();
        }
    }
}
