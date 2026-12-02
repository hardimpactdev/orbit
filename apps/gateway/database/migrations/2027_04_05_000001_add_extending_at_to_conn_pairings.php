<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * When the Gateway asked a Conn Server to extend a held session whose outcome it has not recorded, and the claim of the latest
 * such attempt (docs/reference/conn.md#session-lifetimes). While `extending_at` is set the session's end is unknown, so a withdrawn
 * session is never settled at its earlier end; only the attempt that holds the claim may clear it. Existing rows have no extension
 * in flight. `orbit_held` records that the server's client list named the held session `orbit-held-session`, the Orbit-held provenance
 * a Conn Server from 0.7.1 records; a session held before that stays unmarked until it is replaced.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('conn_pairings', function (Blueprint $table): void {
            $table->timestamp('extending_at')->nullable();
            $table->uuid('extend_claim')->nullable();
            $table->boolean('orbit_held')->default(false);
        });
    }

    public function down(): void
    {
        Schema::table('conn_pairings', function (Blueprint $table): void {
            $table->dropColumn(['extending_at', 'extend_claim', 'orbit_held']);
        });
    }
};
