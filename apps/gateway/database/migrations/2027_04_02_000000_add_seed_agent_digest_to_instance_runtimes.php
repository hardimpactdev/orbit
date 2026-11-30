<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The digest of the agent folder and its links that a default's current seed snapshot holds (RefreshDefaultAgentInstructions::digest),
 * recorded by the run that took the snapshot. Null for a seed taken without them: the refresh retakes it.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('instance_runtimes', function (Blueprint $table): void {
            $table->string('seed_agent_digest', 64)->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('instance_runtimes', function (Blueprint $table): void {
            $table->dropColumn('seed_agent_digest');
        });
    }
};
