<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The fingerprints of the values Orbit wrote into an Instance's `.env`, by key (`environment_written_fingerprints`), and those a run
 * staged at its start for its projection (`environment_staged_fingerprints`); see EnvironmentFingerprints. A container `env:sync`
 * removes an assignment only when its value has its key's fingerprint. A row starts empty: no value Orbit wrote before can be
 * recovered without a plain value, so a key from before is never removed (docs/cli/env/sync.mdx#on-a-container-instance).
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('instances', function (Blueprint $table): void {
            $table->text('environment_written_fingerprints')->nullable();
            $table->text('environment_staged_fingerprints')->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('instances', function (Blueprint $table): void {
            $table->dropColumn(['environment_written_fingerprints', 'environment_staged_fingerprints']);
        });
    }
};
