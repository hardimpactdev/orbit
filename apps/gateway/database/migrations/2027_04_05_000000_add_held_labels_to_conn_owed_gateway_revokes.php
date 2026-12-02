<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;

/**
 * The client labels of the held sessions an unregistered host server still has, which the Gateway revokes before it logs the kept
 * admin session out, and when that logout started: from then on no registration may use the bearer again
 * (docs/reference/conn.md#unregister-a-host-server). Existing rows owe no held revoke and have no logout in flight.
 */
return new class extends Migration
{
    public function up(): void
    {
        Schema::table('conn_owed_gateway_revokes', function (Blueprint $table): void {
            $table->json('held_labels')->nullable();
            $table->timestamp('logout_started_at')->nullable();
        });
    }

    public function down(): void
    {
        Schema::table('conn_owed_gateway_revokes', function (Blueprint $table): void {
            $table->dropColumn(['held_labels', 'logout_started_at']);
        });
    }
};
