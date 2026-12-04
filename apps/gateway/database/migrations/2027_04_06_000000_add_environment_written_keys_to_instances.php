<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The key names Orbit has proven written into a container Instance's `.env` (docs/cli/env/sync.mdx#on-a-container-instance): a
 * container `env:sync` removes an owned key that is no longer stored only when it is also in this set. The create, a clone, a
 * migration from a host checkout and each sync's key-only receipt add to it; a removal takes keys out. A row starts empty: the
 * next migration fills it once from the syncs that wrote keys before this set existed.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('instances', function (Blueprint $table): void {
            $table->text('environment_written_keys')->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('instances', function (Blueprint $table): void {
            $table->dropColumn('environment_written_keys');
        });
    }
};
