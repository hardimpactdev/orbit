<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Support\Facades\DB;

/**
 * Once, for each container Instance (one with a runtime row): the keys that a container `env:sync` before
 * `environment_written_keys` existed reported as `written` or `added`. Those lines are Orbit's writes, such as the websocket keys
 * of Instance 4321, so the next sync after a detach removes them. Nothing else counts: a key in `unchanged` matched a line that
 * may not be Orbit's, and a key that an older detach recorded as owned is no write. Such a key is never removed. A row that
 * already has keys keeps them.
 */
return new class extends Migration
{
    public function up(): void
    {
        $instances = DB::table('instance_runtimes')->distinct()->pluck('instance_id');
        foreach ($instances as $instanceId) {
            if (DB::table('instances')->where('id', $instanceId)->whereNotNull('environment_written_keys')->exists()) {
                continue;
            }
            $keys = [];
            $results = DB::table('operations')->where('target_type', 'instance')->where('target_id', $instanceId)
                ->where('kind', 'instance.connection_environment')->where('status', 'succeeded')->orderBy('id')->pluck('result');
            foreach ($results as $raw) {
                $result = is_string($raw) ? json_decode($raw, true) : null;
                $environment = is_array($result) && is_array($result['environment'] ?? null) ? $result['environment'] : [];
                foreach (['written', 'added'] as $list) {
                    foreach (is_array($environment[$list] ?? null) ? $environment[$list] : [] as $key) {
                        if (is_string($key)) {
                            $keys[$key] = true;
                        }
                    }
                }
            }
            if ($keys === []) {
                continue;
            }
            $keys = array_keys($keys);
            sort($keys, SORT_STRING);
            DB::table('instances')->where('id', $instanceId)->update(['environment_written_keys' => json_encode($keys, JSON_THROW_ON_ERROR)]);
        }
    }

    public function down(): void
    {
        // The set it filled stays; the previous migration's down drops the column.
    }
};
