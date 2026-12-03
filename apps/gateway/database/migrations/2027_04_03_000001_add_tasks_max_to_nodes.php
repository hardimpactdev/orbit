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
        Schema::table('nodes', static function (Blueprint $table): void {
            $table->unsignedInteger('tasks_max')->nullable()->after('ci_nested_hosting');
        });

        DB::table('nodes')->where('name', 'beast')->update(['tasks_max' => 12]);
    }

    public function down(): void
    {
        Schema::table('nodes', static function (Blueprint $table): void {
            $table->dropColumn('tasks_max');
        });
    }
};
