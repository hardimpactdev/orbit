<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * Whether a default's seed is composable (docs/reference/gateway-engine.md#which-kinds-run-on-the-engine): it holds the seed
 * manifest and a converted app account. Null until a seed take reports it; a default with no fact is not composable.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('instance_runtimes', function (Blueprint $table): void {
            $table->boolean('seed_composable')->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('instance_runtimes', function (Blueprint $table): void {
            $table->dropColumn('seed_composable');
        });
    }
};
