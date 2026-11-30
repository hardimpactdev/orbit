<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Support\Facades\DB;

/**
 * The Gateway's scheduler is its `orbit-gateway-scheduler.timer`, not a Process (docs/reference/gateway-recovery.md). A Node Process
 * that ran the Gateway's `schedule:work` would report a unit no release starts any more, so its row goes. The release keeps the
 * host's definition record under `/var/lib/orbit/gateway-processes`, so a rollback to a release from before the timer still starts it.
 */
return new class extends Migration
{
    public function up(): void
    {
        $rows = DB::table('processes')->where('owner_type', 'App\\Models\\Node')->where('runtime', 'systemd')
            ->where('name', 'schedule-work')->get(['id', 'runtime_config']);
        foreach ($rows as $row) {
            $config = json_decode((string) $row->runtime_config, true);
            $command = is_array($config) ? ($config['command'] ?? null) : null;
            if (is_array($command) && ($command[2] ?? null) === 'schedule:work') {
                DB::table('processes')->where('id', $row->id)->delete();
            }
        }
    }

    public function down(): void {}
};
