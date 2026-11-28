<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The receipt status that settles a fenced step when its step names one, such as `output` for a `systemd.unit.ensure` that
 * reports its read-back; a step without one takes its action's own.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('operation_engine_steps', function (Blueprint $table): void {
            $table->string('success', 16)->nullable()->after('optional');
        });
    }

    public function down(): void
    {
        Schema::table('operation_engine_steps', function (Blueprint $table): void {
            $table->dropColumn('success');
        });
    }
};
