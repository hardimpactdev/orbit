<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    private const array Kinds = ['conn.launch', 'conn.launch_inspect', 'conn.launch_dispatch', 'conn.environment_restart'];

    public function up(): void
    {
        DB::transaction(function (): void {
            DB::unprepared('DROP TRIGGER IF EXISTS operations_version_launch_retry');
            DB::unprepared('DROP TRIGGER IF EXISTS operations_version_admission');
            (require __DIR__.'/2027_03_08_000004_pin_operation_versions.php')->installAdmissionFence();
            // Recorded Operations of the removed kinds stay as history; only the version declarations that admitted them go.
            DB::table('operation_version_dependencies')->whereIn('kind', self::Kinds)->orWhereIn('child_kind', self::Kinds)->delete();
            DB::table('deprecated_operation_versions')->whereIn('kind', self::Kinds)->delete();
            Schema::table('executor_wake_notices', function (Blueprint $table): void {
                // Keep reconcile_conn writable while the outgoing Gateway (and rollbacks) still insert it;
                // default false lets this release omit the column so a later migration can drop it safely.
                $table->boolean('reconcile_conn')->default(false)->change();
            });
        });
        Schema::dropIfExists('conn_launch_intents');
    }
};
