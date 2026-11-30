<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The kinds whose composed plan a Project runs (docs/reference/gateway-engine.md#which-kinds-run-on-the-engine): a rollout record,
 * deleted with the predating plans. Every Project starts dark.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('projects', function (Blueprint $table): void {
            $table->json('engine_composed')->default('[]');
        });
    }

    public function down(): void
    {
        Schema::table('projects', function (Blueprint $table): void {
            $table->dropColumn('engine_composed');
        });
    }
};
