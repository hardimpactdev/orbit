<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

return new class extends Migration
{
    public function up(): void
    {
        Schema::table('tasks', static function (Blueprint $table): void {
            $table->string('mode', 16)->nullable()->after('status');
            $table->timestamp('auto_queued_at')->nullable()->after('mode');
        });

        // Existing top-level tasks migrated from before ADR 0276 stay manual; new tasks default to automatic.
        DB::table('tasks')->whereNull('parent_id')->update(['mode' => 'manual']);
    }

    public function down(): void
    {
        Schema::table('tasks', static function (Blueprint $table): void {
            $table->dropColumn(['mode', 'auto_queued_at']);
        });
    }
};
